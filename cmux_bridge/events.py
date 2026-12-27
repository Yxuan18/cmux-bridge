"""Blocking subscriptions: the `cmux events` stream and a transcript file watch."""

from __future__ import annotations

import json
import os
import queue
import select
import subprocess
import threading
import time

from . import config
from .util import run

EMPTY = object()  # timeout, nothing arrived


def snapshot_latest_seq() -> int | None:
    cp = run([config.CMUX_BIN, "events", "--snapshot"], timeout=config.CS_TIMEOUT)
    if cp.returncode != 0:
        return None
    try:
        d = json.loads(cp.stdout or "null")
    except json.JSONDecodeError:
        return None
    if isinstance(d, dict):
        seq = (d.get("resume") or {}).get("latest_seq")
        if isinstance(seq, int):
            return seq
    return None


class EventStream:
    """`cmux events` read line by line in a thread.

    after_seq=None subscribes from "now": the server's ack frame (first frame,
    ~15 ms) carries `resume.next_seq`; wait_ack() blocks until it is parsed.
    after_seq=<n> replays retained events after n first (fallback path).
    """

    def __init__(self, after_seq: int | None = None):
        self.after_seq = after_seq
        self.q: queue.Queue = queue.Queue()
        self.proc: subprocess.Popen | None = None
        self._thread: threading.Thread | None = None
        self._ack: dict | None = None
        self._ack_ready = threading.Event()

    def __enter__(self) -> "EventStream":
        argv = [config.CMUX_BIN, "events"]
        if self.after_seq is not None:
            argv += ["--after", str(self.after_seq)]
        argv.append("--no-heartbeat")
        self.proc = subprocess.Popen(
            argv,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            stdin=subprocess.DEVNULL,
            text=True,
            bufsize=1,
            shell=False,
        )
        self._thread = threading.Thread(target=self._reader, daemon=True)
        self._thread.start()
        return self

    def _reader(self) -> None:
        try:
            assert self.proc is not None and self.proc.stdout is not None
            for line in self.proc.stdout:
                line = line.strip()
                if not line:
                    continue
                try:
                    ev = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if not isinstance(ev, dict):
                    continue
                if ev.get("type") == "ack":
                    self._ack = ev
                    self._ack_ready.set()
                elif ev.get("type") == "event":
                    self.q.put(ev)
        except (OSError, ValueError):
            pass
        finally:
            self._ack_ready.set()  # unblock a waiter even if the stream never acks
            self.q.put(None)  # EOF sentinel: stream closed

    def wait_ack(self, timeout: float) -> bool:
        """True when the subscription ack was received (next_seq is available)."""
        if not self._ack_ready.wait(timeout):
            return False
        return self._ack is not None and self.next_seq() is not None

    def next_seq(self) -> int | None:
        ack = self._ack or {}
        seq = (ack.get("resume") or {}).get("next_seq")
        return seq if isinstance(seq, int) else None

    def next(self, timeout: float):
        """Return an event dict, EMPTY on timeout, or None when the stream closed."""
        try:
            return self.q.get(timeout=max(0.0, timeout))
        except queue.Empty:
            return EMPTY

    def __exit__(self, *exc) -> None:
        p = self.proc
        if p is not None and p.poll() is None:
            p.terminate()
            try:
                p.wait(timeout=2)
            except subprocess.TimeoutExpired:
                p.kill()


class FileWatch:
    """Wake `on_change()` when a file is appended/rewritten, via kqueue (Darwin).

    start() returns False when kqueue is unavailable or the file cannot be
    opened; callers then fall back to a timed re-check.
    """

    def __init__(self, path: str, on_change):
        self.path = path
        self.on_change = on_change
        self._file_fd: int | None = None
        self._kq: select.kqueue | None = None
        self._stop_r: int | None = None
        self._stop_w: int | None = None
        self._thread: threading.Thread | None = None

    def start(self) -> bool:
        try:
            self._file_fd = os.open(self.path, os.O_RDONLY)
            self._kq = select.kqueue()
            self._stop_r, self._stop_w = os.pipe()
            self._kq.control(
                [
                    select.kevent(
                        self._file_fd,
                        filter=select.KQ_FILTER_VNODE,
                        flags=select.KQ_EV_ADD | select.KQ_EV_CLEAR,
                        fflags=(
                            select.KQ_NOTE_WRITE
                            | select.KQ_NOTE_EXTEND
                            | select.KQ_NOTE_RENAME
                            | select.KQ_NOTE_DELETE
                        ),
                    ),
                    select.kevent(
                        self._stop_r,
                        filter=select.KQ_FILTER_READ,
                        flags=select.KQ_EV_ADD | select.KQ_EV_CLEAR,
                    ),
                ],
                0,
                0,
            )
        except (OSError, AttributeError, NotImplementedError, ValueError):
            self._close()
            return False
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()
        return True

    def _run(self) -> None:
        while True:
            try:
                evs = self._kq.control(None, 4, None)
            except (OSError, ValueError):
                return
            for ev in evs:
                if ev.ident == self._stop_r:
                    return
                if ev.filter == select.KQ_FILTER_VNODE and ev.ident == self._file_fd:
                    self.on_change()

    def stop(self) -> None:
        w = self._stop_w
        if w is not None:
            try:
                os.write(w, b"x")
            except OSError:
                pass
        t = self._thread
        if t is not None and t is not threading.current_thread():
            t.join(timeout=1.0)
        self._close()

    def _close(self) -> None:
        for attr in ("_kq", "_file_fd", "_stop_r", "_stop_w"):
            v = getattr(self, attr)
            if v is None:
                continue
            setattr(self, attr, None)
            try:
                v.close() if hasattr(v, "close") else os.close(v)
            except OSError:
                pass


def wait_file_change(path: str, timeout: float) -> bool:
    """Block up to `timeout` for an append to `path` (kqueue one-shot).

    Returns False on timeout or when kqueue is unavailable; the caller treats
    both as "re-read the file now".
    """
    try:
        fd = os.open(path, os.O_RDONLY)
    except OSError:
        time.sleep(timeout)  # no event source yet: bounded wait for the file to appear
        return False
    kq = None
    try:
        kq = select.kqueue()
        ev = select.kevent(
            fd,
            filter=select.KQ_FILTER_VNODE,
            flags=select.KQ_EV_ADD | select.KQ_EV_CLEAR,
            fflags=select.KQ_NOTE_WRITE | select.KQ_NOTE_EXTEND,
        )
        kq.control([ev], 0, 0)
        return bool(kq.control([], 1, timeout))
    except (OSError, AttributeError, NotImplementedError, ValueError):
        time.sleep(timeout)
        return False
    finally:
        if kq is not None:
            try:
                kq.close()
            except OSError:
                pass
        try:
            os.close(fd)
        except OSError:
            pass
