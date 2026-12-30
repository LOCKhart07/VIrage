"""Thread inspection used to find the title's code in a port's process."""

import ctypes
import os
import sys
import threading
import time

import pytest

from virage import inject

pytestmark = pytest.mark.skipif(sys.platform != "win32", reason="Windows thread inspection")


def test_a_running_threads_instruction_pointer_is_read():
    """The thread waits inside Windows (Sleep through ctypes releases the GIL), so
    suspending it never stops a thread that holds the interpreter's lock."""
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.OpenThread.restype = ctypes.c_void_p
    kernel32.CloseHandle.argtypes = (ctypes.c_void_p,)
    kernel32.SuspendThread.restype = ctypes.c_uint32
    kernel32.SuspendThread.argtypes = (ctypes.c_void_p,)
    kernel32.ResumeThread.argtypes = (ctypes.c_void_p,)
    kernel32.GetThreadContext.argtypes = (ctypes.c_void_p, ctypes.c_void_p)
    started = threading.Event()
    ids = []

    def wait_in_windows():
        ids.append(kernel32.GetCurrentThreadId())
        started.set()
        kernel32.Sleep(2000)

    worker = threading.Thread(target=wait_in_windows, daemon=True)
    worker.start()
    started.wait(5)
    time.sleep(0.2)
    rip = inject._thread_rip(kernel32, ids[0])
    worker.join(5)
    assert rip and rip > 0x10000


def test_a_missing_thread_has_no_instruction_pointer():
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.OpenThread.restype = ctypes.c_void_p
    assert inject._thread_rip(kernel32, 0) is None


def lay_out(kernel32, protect):
    """A header with the PE identity (0x1234, 0x3000) and an entry point on its 2nd page."""
    kernel32.VirtualAlloc.restype = ctypes.c_void_p
    kernel32.VirtualAlloc.argtypes = (
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.c_uint32,
        ctypes.c_uint32,
    )
    kernel32.VirtualProtect.argtypes = (
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.c_uint32,
        ctypes.POINTER(ctypes.c_uint32),
    )
    kernel32.VirtualFree.argtypes = (ctypes.c_void_p, ctypes.c_size_t, ctypes.c_uint32)
    base = kernel32.VirtualAlloc(None, 0x3000, 0x3000, 0x04)
    header = bytearray(0x400)
    header[:2] = b"MZ"
    header[0x3C:0x40] = (0x80).to_bytes(4, "little")
    header[0x80:0x84] = b"PE\0\0"
    header[0x88:0x8C] = (0x1234).to_bytes(4, "little")
    header[0x80 + 0x18 + 0x10 : 0x80 + 0x18 + 0x14] = (0x1000).to_bytes(4, "little")
    header[0x80 + 0x18 + 0x38 : 0x80 + 0x18 + 0x3C] = (0x3000).to_bytes(4, "little")
    ctypes.memmove(base, bytes(header), len(header))
    old = ctypes.c_uint32()
    assert kernel32.VirtualProtect(base + 0x1000, 0x1000, protect, ctypes.byref(old))
    return base


@pytest.mark.parametrize(("protect", "mapped"), [(0x20, True), (0x04, False)])
def test_the_title_counts_as_mapped_once_its_entry_point_can_run(protect, mapped):
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    base = lay_out(kernel32, protect)
    try:
        assert inject.title_mapped(os.getpid(), (0x1234, 0x3000)) is mapped
        assert not inject.title_mapped(os.getpid(), (0x4321, 0x3000))
    finally:
        kernel32.VirtualFree(base, 0, 0x8000)
