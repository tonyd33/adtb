import contextlib
import dis
import inspect
import linecache
import sys
import threading
import time
import unittest
from collections.abc import Callable, Iterator
from functools import partial
from types import CodeType, ModuleType

import adtb
from adtb import connection, protocol, request
from adtb.messages import Got, Sent
from adtb.protocol import Reply

from ..fake import PATIENCE, Asked, Fake, end, frame

_CHECKED = ("CALL", "CALL_KW", "CALL_FUNCTION_EX", "RESUME")
_AT = sys.monitoring.events.INSTRUCTION
_TOOL = sys.monitoring.DEBUGGER_ID


def _nested(code: CodeType) -> Iterator[CodeType]:
    yield code
    for const in code.co_consts:
        if isinstance(const, CodeType):
            yield from _nested(const)


def _codes(module: ModuleType) -> Iterator[CodeType]:
    """Returns the code of each function and method `module` defines, and of those in them."""
    classes = [c for c in vars(module).values() if isinstance(c, type)]
    for held in [vars(module), *map(vars, classes)]:
        for each in held.values():
            code = getattr(inspect.unwrap(getattr(each, "fget", each)), "__code__", None)
            if isinstance(code, CodeType) and code.co_filename == module.__file__:
                yield from _nested(code)


def _points(code: CodeType) -> dict[int, str]:
    """
    Returns the line of each offset of `code` at which Python may raise a KeyboardInterrupt: after a
    call, the start of a function and a jump back, and in place of a call that blocks.
    """
    out: dict[int, str] = {}
    lines: dict[int, str] = {}
    jumps: list[int] = []
    after = False
    for op in dis.get_instructions(code):
        line = linecache.getline(code.co_filename, op.line_number or 0).strip()
        lines[op.offset] = line
        blocks = op.opname == "BEFORE_WITH" or (op.opname == "CALL" and ".select(" in line)
        if after or blocks:
            out[op.offset] = line
        after = op.opname in _CHECKED
        if op.opname.startswith("JUMP_BACKWARD"):
            jumps.append(op.argval)
    return out | {to: lines[to] for to in jumps}


class Interrupts:
    """Raises a KeyboardInterrupt in one thread at one of the points its waits pass."""

    def __init__(self) -> None:
        self.lines: set[str] = set()
        """The lines interrupted."""
        self.blocked = threading.Event()
        """Set once the call comes to a line where it waits for the server."""
        self._thread = 0
        self._left = 0
        self._points: dict[CodeType, dict[int, str]] = {}

    def __enter__(self) -> "Interrupts":
        sys.monitoring.use_tool_id(_TOOL, "adtb")
        sys.monitoring.register_callback(_TOOL, _AT, self._at)
        for module in (connection, protocol, request, contextlib, threading):
            for code in _codes(module):
                self._points[code] = _points(code)
                sys.monitoring.set_local_events(_TOOL, code, _AT)
        return self

    def __exit__(self, *_: object) -> None:
        for code in self._points:
            sys.monitoring.set_local_events(_TOOL, code, 0)
        sys.monitoring.free_tool_id(_TOOL)

    def stop(self, act: Callable[[], object], at: int) -> bool:
        """Do `act`, interrupted at its point `at` from 0. Returns whether it came to that."""
        self._left = at
        self._thread = threading.get_ident()
        try:
            act()
        except (KeyboardInterrupt, adtb.AdtbError):
            pass
        self._thread = 0
        return self._left < 0

    def _at(self, code: CodeType, offset: int) -> None:
        line = self._points[code].get(offset)
        if line is None or threading.get_ident() != self._thread:
            return
        if ".select(" in line or line == "with at:":
            self.blocked.set()
        self._left -= 1
        if self._left < 0:
            self._thread = 0
            self.lines.add(line)
            raise KeyboardInterrupt


class InterruptTest(unittest.TestCase):
    def interrupted(
        self,
        act: Callable[[adtb.Client], object],
        *,
        beside: bool = False,
        ask: Callable[[adtb.Client], object] = adtb.Client.ping,
    ) -> set[str]:
        """
        Interrupt `act` at each point in turn, `beside` a thread that polls for a reply of its own.
        Another thread does `ask` once `act` waits for the server or has ended. Fail unless each
        other thread gets its reply or learns that the connection ended, and unless the socket of a
        connection that ended is closed. Returns the lines interrupted.
        """
        texts: list[int] = []

        def answer(got: Asked) -> bytes:
            # A Ping, which another thread sends, brings the replies due before it.
            if got.kind == Sent.CALL_TEXT:
                texts.append(got.stream)
            if got.kind != Sent.PING:
                return b""
            due = b"".join(frame(Got.END, stream, end(0)) for stream in texts)
            texts.clear()
            return due + frame(Got.PONG, 0, got.body)

        with Fake(answer) as fake, Interrupts() as interrupts:
            c = fake.connect()
            at, going = 0, True
            while going:
                if c.closed:
                    texts.clear()
                    c = fake.connect()
                interrupts.blocked.clear()
                replies: list[object] = []
                failed: list[BaseException] = []

                def asks(c: adtb.Client = c, failed: list[BaseException] = failed) -> None:
                    interrupts.blocked.wait(PATIENCE)
                    try:
                        ask(c)
                    except BaseException as e:
                        failed.append(e)

                threads = [threading.Thread(target=asks, daemon=True)]
                if beside:
                    first = c.start_text("first")

                    def waits(
                        first: adtb.Pending[adtb.TextReply] = first,
                        replies: list[object] = replies,
                        failed: list[BaseException] = failed,
                    ) -> None:
                        try:
                            replies.append(first.result())
                        except BaseException as e:
                            failed.append(e)

                    threads.append(threading.Thread(target=waits, daemon=True))
                for thread in threads:
                    thread.start()
                until = time.monotonic() + PATIENCE
                while beside and not c._connection._gate.locked() and time.monotonic() < until:
                    time.sleep(0.0001)
                going = interrupts.stop(partial(act, c), at)
                interrupts.blocked.set()
                for thread in threads:
                    thread.join(PATIENCE)
                    self.assertFalse(thread.is_alive(), f"a thread waits for ever: point {at}")
                for error in failed:
                    self.assertIsInstance(error, adtb.AdtbError, f"point {at}")
                for reply in replies:
                    self.assertIsInstance(reply, adtb.TextReply, f"point {at}")
                if c.closed:
                    self.assertEqual(c._connection._sock.fileno(), -1, f"open: point {at}")
                at += 1
        return interrupts.lines

    def test_an_interrupt_at_any_point_of_a_call_stops_no_other_thread(self) -> None:
        def asked(c: adtb.Client) -> None:
            pending = c.start_text("t")
            pending.cancel()
            pending.result()

        lock = "with nullcontext() if again else self._door, self._lock:"
        select = "self._selector.select(left)"
        for name, run, lines in [
            ("alone", partial(self.interrupted, asked), {lock, select}),
            ("beside", partial(self.interrupted, asked, beside=True), {lock, "with at:"}),
            (
                "a close beside a thread that waits",
                partial(self.interrupted, adtb.Client.close, beside=True),
                {lock, "reply.fail(error)", "self.outgoing.clear()"},
            ),
            (
                "a wait another thread ends by a close",
                partial(self.interrupted, asked, ask=adtb.Client.close),
                {lock, select},
            ),
        ]:
            with self.subTest(name):
                self.assertLessEqual(lines, run())

    def test_a_reply_that_has_not_come_is_no_value(self) -> None:
        with self.assertRaises(adtb.ConnectionLostError) as caught:
            Reply[None]().get()
        self.assertTrue(caught.exception.unsettled)
