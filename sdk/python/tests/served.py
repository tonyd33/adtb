"""An `adtb serve` a test owns."""

import atexit
import os
import select
import shutil
import signal
import subprocess
import tempfile
import time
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
    A fresh directory and the servers started in it. Leaving its `with` block, and the end of the
    interpreter before that, stop and reap each server and then remove the directory.
    """

    def __init__(self) -> None:
        self.path = Path(tempfile.mkdtemp(prefix="adtb-py-"))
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
        with (self.path / "serve.log").open("w") as log:
            child = subprocess.Popen(
                [given("ADTB_BIN"), "serve", *args], stdout=subprocess.PIPE, stderr=log, text=True
            )
        self._children.append(child)
        assert child.stdout is not None
        os.set_blocking(child.stdout.fileno(), False)
        printed = b""
        until = time.monotonic() + PATIENCE
        while printed.count(b"\n") < listeners:
            left = until - time.monotonic()
            if left > 0 and select.select([child.stdout], [], [], left)[0]:
                read = os.read(child.stdout.fileno(), 4096)
                printed += read
            if left <= 0 or not read:
                raise AssertionError(f"adtb serve: {(self.path / 'serve.log').read_text()}")
        lines = printed.decode().splitlines()
        return [line.removeprefix("listening on adt://") for line in lines]

    def remove(self) -> None:
        for child in self._children:
            child.terminate()
        for child in self._children:
            try:
                child.wait(PATIENCE)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
            if child.stdout is not None:
                child.stdout.close()
        self._children.clear()
        shutil.rmtree(self.path, ignore_errors=True)
        atexit.unregister(self.remove)
        signal.signal(signal.SIGTERM, self._before)
