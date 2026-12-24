"""An `adtb serve` a test owns."""

import atexit
import os
import select
import shutil
import signal
import subprocess
import tempfile
import threading
import time
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from types import FrameType, TracebackType
from typing import Self

PATIENCE = 20.0
"""How long a server has to print its addresses, and to exit once asked to, in seconds."""


def given(name: str) -> str:
    """Returns the variable `name` the `sdk` stage sets."""
    value = os.environ.get(name, "")
    assert value, f"{name} is not set"
    return value


def run(*args: str, text: str = "") -> str:
    """Run `adtb ARGS` to its end and return its standard output."""
    done = subprocess.run(
        [given("ADTB_BIN"), *args], input=text, capture_output=True, text=True, timeout=PATIENCE
    )
    assert done.returncode == 0, f"adtb {args}: {done.stderr}"
    return done.stdout


def _terminated(_: int, __: FrameType | None) -> None:
    # unittest records any other exception as a failure of the test and goes on.
    raise KeyboardInterrupt


class Home:
    """
    A fresh directory and the servers started in it, by any thread. Leaving its `with` block, and
    the end of the interpreter before that, stop and reap each server and then remove the directory.
    Make one in the main thread.
    """

    def __init__(self) -> None:
        self.started = 0
        self.reaped = 0
        for left in Path(tempfile.gettempdir()).glob("adtb-py-*-*"):
            # Its process was killed before it removed it.
            if (pid := left.name.split("-")[2]).isdigit() and not Path("/proc", pid).exists():
                shutil.rmtree(left, ignore_errors=True)
        self.path = Path(tempfile.mkdtemp(prefix=f"adtb-py-{os.getpid()}-"))
        # Guards the fields below and the two counts. None is started once it is closed.
        self._lock = threading.Lock()
        self._closed = False
        self._children: list[subprocess.Popen[str]] = []
        atexit.register(self.remove)
        self._before = signal.signal(signal.SIGTERM, _terminated)

    def __enter__(self) -> Self:
        return self

    def __exit__(
        self, _: type[BaseException] | None, __: BaseException | None, ___: TracebackType | None
    ) -> None:
        self.remove()

    def serve(self, *args: str, listeners: int) -> list[str]:
        """Start `adtb serve ARGS`. Returns the address of each of its `listeners`, in order."""
        return self._serve([given("ADTB_BIN"), "serve", *args], self.path, listeners, PATIENCE)[1]

    @contextmanager
    def serving(
        self, program: str, *args: str, directory: Path, patience: float
    ) -> Iterator[str]:
        """
        Lend the address of `program serve ARGS`, run in `directory`, which has `patience` seconds
        to listen on its one listener. Stop and reap it after.
        """
        child, (address,) = self._serve([program, "serve", *args], directory, 1, patience)
        try:
            yield address
        finally:
            self._stop([child])

    def _serve(
        self, command: list[str], directory: Path, listeners: int, patience: float
    ) -> tuple[subprocess.Popen[str], list[str]]:
        log = directory / "serve.log"
        with log.open("w") as to, self._lock:
            if self._closed:
                raise RuntimeError("the servers are stopped")
            child = subprocess.Popen(
                command, cwd=directory, stdout=subprocess.PIPE, stderr=to, text=True
            )
            self._children.append(child)
            self.started += 1
        assert child.stdout is not None
        os.set_blocking(child.stdout.fileno(), False)
        printed = b""
        until = time.monotonic() + patience
        try:
            while printed.count(b"\n") < listeners:
                left = until - time.monotonic()
                read = b""
                if left > 0 and select.select([child.stdout], [], [], left)[0]:
                    read = os.read(child.stdout.fileno(), 4096)
                    printed += read
                if left <= 0 or not read:
                    raise AssertionError(f"adtb serve does not listen: {log.read_text()}")
        except BaseException:
            self._stop([child])
            raise
        lines = printed.decode().splitlines()
        return child, [line.removeprefix("listening on adt://") for line in lines]

    def _stop(self, children: list[subprocess.Popen[str]]) -> None:
        """Ask `children` to exit, kill each that does not in time, and reap them."""
        for child in children:
            child.terminate()
        for child in children:
            try:
                child.wait(PATIENCE)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
            with self._lock:
                if child in self._children:
                    self._children.remove(child)
                    self.reaped += 1
            if child.stdout is not None:
                child.stdout.close()

    def stop(self) -> None:
        """Stop and reap every server and start no other."""
        with self._lock:
            self._closed = True
            children = list(self._children)
        self._stop(children)

    def remove(self) -> None:
        self.stop()
        shutil.rmtree(self.path, ignore_errors=True)
        atexit.unregister(self.remove)
        signal.signal(signal.SIGTERM, self._before)
