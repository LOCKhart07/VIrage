"""The game's process tree: the process the runner starts and every process it starts in
turn, directly or not, including a process that starts again in a new one.

Ports do not all render in the process the runner starts. A launcher may start the engine
as a child, and an engine may start itself again (a restart after a first start that
failed, or the title asking for a new game): the frames then come from a child or a
grandchild whose parent may already have ended. The runner loads virage.dll into the
process that runs the title (`record.Injector`) and leaves the whole tree out of the background
load it measures, so only other programs count as background.

The started process is put in a job object of the runner's own (no limits, nothing else
changes): every process it starts, and every process those start, is in that job from its
creation, however briefly its parent lived. The job's process list is the tree. Where
Windows refuses the job, the tree follows parent ids instead: a process joins when its
parent is a member and it was created after that parent and, if the parent has ended,
before the runner saw it gone, so a process id that Windows gave again to an unrelated
process never brings that process, or its children, in.

The runner keeps a handle to each process of the tree until the end of the run: Windows
then gives its id to no other process, and its exit code can be read after it ended, also
when the runner did not start it.

Only process ids are recorded, no process name. At the end of the run the folder of a
program left running is compared with the port's (`ProcessTree.other_programs`), and
neither stored nor logged.
"""

import ctypes
import os
import threading
import time
from ctypes import wintypes
from pathlib import Path

TH32CS_SNAPPROCESS = 0x2
TH32CS_SNAPMODULE = 0x8
INVALID_HANDLE_VALUE = ctypes.c_void_p(-1).value
PROCESS_TERMINATE = 0x0001
PROCESS_SET_QUOTA = 0x0100
JOB_OBJECT_BASIC_PROCESS_ID_LIST = 3
PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
SYNCHRONIZE = 0x00100000
ERROR_BAD_LENGTH = 24
WAIT_OBJECT_0 = 0


class _ProcessEntry(ctypes.Structure):
    _fields_ = [
        ("dwSize", wintypes.DWORD),
        ("cntUsage", wintypes.DWORD),
        ("th32ProcessID", wintypes.DWORD),
        ("th32DefaultHeapID", ctypes.c_size_t),
        ("th32ModuleID", wintypes.DWORD),
        ("cntThreads", wintypes.DWORD),
        ("th32ParentProcessID", wintypes.DWORD),
        ("pcPriClassBase", ctypes.c_long),
        ("dwFlags", wintypes.DWORD),
        # Part of the struct layout only: never read it (process names are private).
        ("szExeFile", ctypes.c_wchar * 260),
    ]


class _ModuleEntry(ctypes.Structure):
    _fields_ = [
        ("dwSize", wintypes.DWORD),
        ("th32ModuleID", wintypes.DWORD),
        ("th32ProcessID", wintypes.DWORD),
        ("GlblcntUsage", wintypes.DWORD),
        ("ProccntUsage", wintypes.DWORD),
        ("modBaseAddr", ctypes.c_void_p),
        ("modBaseSize", wintypes.DWORD),
        ("hModule", wintypes.HMODULE),
        ("szModule", ctypes.c_wchar * 256),
        ("szExePath", ctypes.c_wchar * 260),
    ]


def _kernel32():
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.CreateToolhelp32Snapshot.restype = wintypes.HANDLE
    kernel32.CreateToolhelp32Snapshot.argtypes = (wintypes.DWORD, wintypes.DWORD)
    kernel32.Process32FirstW.argtypes = (wintypes.HANDLE, ctypes.POINTER(_ProcessEntry))
    kernel32.Process32NextW.argtypes = (wintypes.HANDLE, ctypes.POINTER(_ProcessEntry))
    kernel32.Module32FirstW.argtypes = (wintypes.HANDLE, ctypes.POINTER(_ModuleEntry))
    kernel32.Module32NextW.argtypes = (wintypes.HANDLE, ctypes.POINTER(_ModuleEntry))
    kernel32.OpenProcess.restype = wintypes.HANDLE
    kernel32.OpenProcess.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
    kernel32.GetProcessTimes.argtypes = (wintypes.HANDLE, *[ctypes.POINTER(wintypes.FILETIME)] * 4)
    kernel32.GetSystemTimeAsFileTime.argtypes = (ctypes.POINTER(wintypes.FILETIME),)
    kernel32.TerminateProcess.argtypes = (wintypes.HANDLE, wintypes.UINT)
    kernel32.WaitForSingleObject.argtypes = (wintypes.HANDLE, wintypes.DWORD)
    kernel32.GetExitCodeProcess.argtypes = (wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD))
    kernel32.QueryFullProcessImageNameW.argtypes = (
        wintypes.HANDLE,
        wintypes.DWORD,
        wintypes.LPWSTR,
        ctypes.POINTER(wintypes.DWORD),
    )
    kernel32.CreateJobObjectW.restype = wintypes.HANDLE
    kernel32.CreateJobObjectW.argtypes = (ctypes.c_void_p, wintypes.LPCWSTR)
    kernel32.AssignProcessToJobObject.argtypes = (wintypes.HANDLE, wintypes.HANDLE)
    kernel32.QueryInformationJobObject.argtypes = (
        wintypes.HANDLE,
        ctypes.c_int,
        ctypes.c_void_p,
        wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD),
    )
    kernel32.CloseHandle.argtypes = (wintypes.HANDLE,)
    return kernel32


def _filetime(value):
    return (value.dwHighDateTime << 32) | value.dwLowDateTime


def processes():
    """(pid, parent pid) of every process now."""
    kernel32 = _kernel32()
    snapshot = kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    if not snapshot or snapshot == INVALID_HANDLE_VALUE:
        return []
    found = []
    try:
        entry = _ProcessEntry(dwSize=ctypes.sizeof(_ProcessEntry))
        more = kernel32.Process32FirstW(snapshot, ctypes.byref(entry))
        while more:
            found.append((entry.th32ProcessID, entry.th32ParentProcessID))
            more = kernel32.Process32NextW(snapshot, ctypes.byref(entry))
    finally:
        kernel32.CloseHandle(snapshot)
    return found


def process_times(process):
    """(created, ended) of the process behind a handle, in FILETIME ticks; None if unknown."""
    times = [wintypes.FILETIME() for _ in range(4)]
    if not _kernel32().GetProcessTimes(process, *(ctypes.byref(t) for t in times)):
        return None, None
    return _filetime(times[0]) or None, _filetime(times[1]) or None


def creation_time(pid):
    """When process `pid` was created (FILETIME ticks), or None if it cannot be opened."""
    kernel32 = _kernel32()
    process = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not process:
        return None
    try:
        return process_times(process)[0]
    finally:
        kernel32.CloseHandle(process)


def open_process(pid, created):
    """A handle to wait on process `pid` and read its exit code; None if Windows refuses, or
    if the process created at `created` is gone and its id given to another."""
    kernel32 = _kernel32()
    process = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, False, pid)
    if process and process_times(process)[0] != created:
        kernel32.CloseHandle(process)
        return None
    return process or None


def in_folder(process, folder):
    """Whether the program of the process behind a handle lies in `folder` or below it."""
    path = ctypes.create_unicode_buffer(32768)
    size = wintypes.DWORD(len(path))
    if not _kernel32().QueryFullProcessImageNameW(process, 0, path, ctypes.byref(size)):
        return False
    return Path(os.path.normcase(path.value)).is_relative_to(os.path.normcase(folder))


def windowed_pids():
    """The ids of the processes that have a visible window of their own."""
    user32 = ctypes.WinDLL("user32")
    found = set()

    @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    def note(window, _):
        if user32.IsWindowVisible(window):
            pid = wintypes.DWORD()
            user32.GetWindowThreadProcessId(window, ctypes.byref(pid))
            found.add(pid.value)
        return True

    user32.IsWindowVisible.argtypes = (wintypes.HWND,)
    user32.GetWindowThreadProcessId.argtypes = (wintypes.HWND, ctypes.POINTER(wintypes.DWORD))
    user32.EnumWindows(note, 0)
    return found


def now_filetime():
    value = wintypes.FILETIME()
    _kernel32().GetSystemTimeAsFileTime(ctypes.byref(value))
    return _filetime(value)


def module_loaded(pid, name):
    """Whether process `pid` has a module called `name` (case ignored); None if unknown."""
    kernel32 = _kernel32()
    for _ in range(5):
        snapshot = kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, pid)
        if snapshot and snapshot != INVALID_HANDLE_VALUE:
            break
        # The module list can be in flux while the process loads DLLs: try again.
        if ctypes.get_last_error() != ERROR_BAD_LENGTH:
            return None
        time.sleep(0.005)
    else:
        return None
    try:
        entry = _ModuleEntry(dwSize=ctypes.sizeof(_ModuleEntry))
        more = kernel32.Module32FirstW(snapshot, ctypes.byref(entry))
        while more:
            if entry.szModule.lower() == name.lower():
                return True
            more = kernel32.Module32NextW(snapshot, ctypes.byref(entry))
        return False
    finally:
        kernel32.CloseHandle(snapshot)


def job_for(pid):
    """A job of our own holding process `pid` (and so all it starts), or None."""
    kernel32 = _kernel32()
    job = kernel32.CreateJobObjectW(None, None)
    if not job:
        return None
    if not add_to_job(job, pid):
        kernel32.CloseHandle(job)
        return None
    return job


def add_to_job(job, pid):
    """Puts process `pid` in `job`; False if Windows refuses."""
    kernel32 = _kernel32()
    process = kernel32.OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, False, pid)
    if not process:
        return False
    try:
        return bool(kernel32.AssignProcessToJobObject(job, process))
    finally:
        kernel32.CloseHandle(process)


def job_pids(job, room=4096):
    """The ids of the processes now in `job`."""
    kernel32 = _kernel32()

    class _List(ctypes.Structure):
        _fields_ = [
            ("assigned", wintypes.DWORD),
            ("listed", wintypes.DWORD),
            ("ids", ctypes.c_size_t * room),
        ]

    found = _List()
    if not kernel32.QueryInformationJobObject(
        job, JOB_OBJECT_BASIC_PROCESS_ID_LIST, ctypes.byref(found), ctypes.sizeof(found), None
    ):
        return set()
    return {int(found.ids[i]) for i in range(min(found.listed, room))}


class ProcessTree:
    """The started process and its descendants; safe to use from several threads. `folder`
    is the port's own, to tell its programs from others it opened."""

    def __init__(self, root_pid, folder=None):
        self.folder = folder
        # Right after the start: the process has rarely had time to start another.
        self.job = job_for(root_pid)
        self._lock = threading.Lock()
        self._started = time.monotonic()
        # pid -> member; an ended member stays (its id may still name it in counters).
        self.members = {}
        self.root = root_pid
        self._join(root_pid, None, creation_time(root_pid))
        # What it started before the job held it is not in the job: look until a whole look
        # finds nothing new. From then on, all they start is in the job.
        while self.refresh(whole=True):
            pass

    def _join(self, pid, parent, created):
        member = {
            "pid": pid,
            "parent": parent,
            "created": created,
            "joined_s": round(time.monotonic() - self._started, 3),
            "gone": None,
            "handle": open_process(pid, created) if created is not None else None,
        }
        self.members[pid] = member
        return member

    def _unchanged(self, in_job):
        """Whether the job holds just the live members: no look at every process then,
        as this runs several times a second while the game is measured."""
        live = [m for m in self.members.values() if m["gone"] is None]
        return in_job == {m["pid"] for m in live} and not any(map(self._gone, live))

    @staticmethod
    def _gone(member):
        """Whether a member's process has ended, or its id now names another one."""
        if member["handle"]:
            return _kernel32().WaitForSingleObject(member["handle"], 0) == WAIT_OBJECT_0
        return member["created"] is None or creation_time(member["pid"]) != member["created"]

    def refresh(self, whole=False):
        """Takes in new descendants and notes ended members; returns the new members.
        `whole`: look at every process, also when the job holds just the known ones."""
        with self._lock:
            in_job = job_pids(self.job) if self.job else set()
            if self.job and not whole and self._unchanged(in_job):
                return []
            listed = processes()
            now = now_filetime()
            alive = {pid for pid, _ in listed}
            for member in self.members.values():
                if member["gone"] is not None:
                    continue
                pid = member["pid"]
                if pid not in alive or (member["created"] is not None and self._gone(member)):
                    member["gone"] = now
            joined = []
            changed = True
            # Several levels can appear between two looks: repeat until nothing joins.
            while changed:
                changed = False
                for pid, parent in listed:
                    if pid == parent or (parent not in self.members and pid not in in_job):
                        continue
                    known = self.members.get(pid)
                    if known is not None and known["gone"] is None:
                        continue
                    created = creation_time(pid)
                    if known is not None and created == known["created"]:
                        continue
                    if pid not in in_job:
                        father = self.members[parent]
                        if (
                            created is None
                            or father["created"] is None
                            or created < father["created"]
                            or (father["gone"] is not None and created > father["gone"])
                        ):
                            continue
                        if self.job:
                            # Started before its parent was in the job: what it starts from
                            # now on is in the job, however briefly it lives.
                            add_to_job(self.job, pid)
                    joined.append(self._join(pid, parent, created))
                    changed = True
            return joined

    def pids(self):
        """Every process id the tree has had, ended members included."""
        with self._lock:
            return set(self.members)

    def live(self):
        with self._lock:
            return [dict(m) for m in self.members.values() if m["gone"] is None]

    def describe(self):
        """The members for run.json, in the order they joined."""
        with self._lock:
            return [
                {
                    "pid": m["pid"],
                    "parent": m["parent"],
                    "joined_s": m["joined_s"],
                    "ended": m["gone"] is not None,
                }
                for m in sorted(self.members.values(), key=lambda m: m["joined_s"])
            ]

    def ended(self, member):
        """Whether a member, as `live` gave it, has ended."""
        return member["created"] is not None and self._gone(member)

    def exit_code(self, member):
        """The exit code of an ended member; None if Windows does not tell."""
        code = wintypes.DWORD()
        if member["handle"] and _kernel32().GetExitCodeProcess(
            member["handle"], ctypes.byref(code)
        ):
            return code.value
        return None

    def last_exit_code(self):
        """The exit code of the member that ended last; None if Windows does not tell."""
        with self._lock:
            members = [m for m in self.members.values() if m["handle"]]
        if not members:
            return None
        return self.exit_code(max(members, key=lambda m: process_times(m["handle"])[1] or 0))

    def other_programs(self, titles=()):
        """The ids of the live members that are not the port's own, such as a browser it
        opened a page in: a program with a visible window that lies outside the port's
        folder and is neither the started process nor one of `titles` (the members that ran
        the title), and all that such a program started."""
        own = {self.root, *(title["pid"] for title in titles)}
        windowed = windowed_pids()
        with self._lock:
            members = dict(self.members)
        others = set()
        # Oldest first: a program comes before what it starts.
        for pid, member in sorted(members.items(), key=lambda m: m[1]["created"] or 0):
            if pid in own or not member["handle"]:
                continue
            if self.folder and in_folder(member["handle"], self.folder):
                continue
            if pid in windowed or member["parent"] in others:
                others.add(pid)
        return {pid for pid in others if members[pid]["gone"] is None}

    def terminate_rest(self, titles=(), timeout_ms=10_000):
        """Ends every member still running (after the root has been ended), except other
        programs (`other_programs`), and waits for each to be gone. Returns the ids it ended
        and those it left running."""
        ended = []
        # Again while there was something to end: it may have started another meanwhile.
        for _ in range(10):
            self.refresh()
            others = self.other_programs(titles)
            rest = [m for m in self.live() if m["pid"] != self.root and m["pid"] not in others]
            if not rest:
                break
            for member in rest:
                if self._terminate(member, timeout_ms):
                    ended.append(member["pid"])
        return ended, sorted(others)

    @staticmethod
    def _terminate(member, timeout_ms):
        """Ends a member and waits for it to be gone; False if it was ending already."""
        kernel32 = _kernel32()
        process = kernel32.OpenProcess(
            PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE,
            False,
            member["pid"],
        )
        if not process:
            return False
        try:
            # Only the process that joined: its id may have been given to another since.
            if process_times(process)[0] != member["created"]:
                return False
            ended = bool(kernel32.TerminateProcess(process, 1))
            # Also when it was already ending (a job closing with the root, say).
            kernel32.WaitForSingleObject(process, timeout_ms)
            return ended
        finally:
            kernel32.CloseHandle(process)

    def close(self):
        """Gives the job and the processes back to Windows; ends nothing."""
        with self._lock:
            handles = [self.job, *(m["handle"] for m in self.members.values())]
            self.job = None
            for member in self.members.values():
                member["handle"] = None
        for handle in filter(None, handles):
            _kernel32().CloseHandle(handle)
