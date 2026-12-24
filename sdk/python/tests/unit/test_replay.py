import json
import os
import re
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from typing import Any
from unittest import mock

import adtb
from adtb import Base
from adtb.messages import Got, Sent

from ..corpus.conns import Conns
from ..corpus.replay import GENERATED, OBSERVED
from ..corpus.trace import Text, read_trace
from ..described import call, described
from ..fake import PATIENCE, Asked, Fake, end, frame

SDK = Path(__file__).parents[2]

SERVER = """
import socket, sys
from pathlib import Path
from adtb.messages import Got, Sent
from tests.fake import Asked, challenge, frame, proof, ready

Path(sys.argv[1], str(__import__("os").getpid())).touch()
at = sys.argv[sys.argv.index("--unix") + 1]
listener = socket.socket(socket.AF_UNIX)
listener.bind(at)
listener.listen()
print(f"listening on adt://{at}", flush=True)
rows = frame(Got.ROWS, 1, bytes([1, 1, 97]))
while True:
    sock, _ = listener.accept()
    if Path("mute").exists():
        sock.recv(1 << 16)
        listener.accept()
    with sock, sock.makefile("rb") as stream:
        stream.read(4)
        hello = None
        while head := stream.read(12):
            asked = Asked(head[8], 0, stream.read(int.from_bytes(head[:4], "little")))
            if hello is None:
                hello = asked
                sock.sendall(challenge(hello))
            elif asked.kind == Sent.GOODBYE:
                if Path("late").exists():
                    sock.sendall(rows)
                break
            else:
                greeting = frame(Got.READY, 0, ready(final=proof("p", hello)))
                sock.sendall(greeting + rows * Path("early").exists())
"""
"""
A server that proves it holds the password `p` and answers a Goodbye by closing the connection. The
files `mute`, `early` and `late` of its directory make it answer nothing, and send a message that
none is due before the Goodbye or after it. It leaves a file named for its process id.
"""

CONNECT = {
    **{"op": "connect", "line": 7, "role": "owner", "bundle": None, "bind": None},
    "expected": "bound",
}
CALL = {
    **{"op": "call", "line": 7, "role": "owner", "bundle": "web-1.0", "name": "named"},
    **{"ordinal": 1, "args": "0161", "args_value": {"n": "a"}, "txn": None, "request": None},
    **{"cancel": False, "expected": "bound"},
}


def trace(*ops: dict[str, Any], **changes: Any) -> dict[str, Any]:
    return {
        **{"format": "adtb-trace", "version": 6, "case": "c", "client_id": "00" * 16},
        **{"passwords": {"owner": "p"}, "setup_roles": ["owner"], "deploy": [], "database": "db"},
        **{"settings": [], "cut": None, "left_out": {}, "typed": 0, "slow": {}, "ops": ops},
        **changes,
    }


class ReplayTest(unittest.TestCase):
    def setUp(self) -> None:
        held = tempfile.TemporaryDirectory(prefix="adtb-py-")
        self.addCleanup(held.cleanup)
        self.path = Path(held.name)
        self.pids = self.path / "pids"
        self.pids.mkdir()
        (self.path / "server.py").write_text(SERVER)
        adtb = self.path / "adtb"
        adtb.write_text(
            f'#!/bin/sh\nexec "{sys.executable}" "{self.path}/server.py" "{self.pids}" "$@"\n'
        )
        adtb.chmod(0o755)

    def at(self, name: str) -> Path:
        return self.path / "traces" / name

    def place(self, name: str, stated: dict[str, Any], *does: str) -> None:
        """Put the trace `stated` in place with an observed file of an earlier replay."""
        setup = self.at(name) / "setup"
        setup.mkdir(parents=True)
        for each in does:
            (setup / each).touch()
        (self.at(name) / OBSERVED).write_text("{}")
        (self.at(name) / "trace.json").write_text(json.dumps(stated))

    def started(self, *args: str) -> subprocess.Popen[str]:
        """Start a replay of the traces, which is killed and reaped at the end of the test."""
        runner = subprocess.Popen(
            [sys.executable, "-m", "tests.corpus.replay", "--traces", str(self.path / "traces")]
            + ["--adtb", str(self.path / "adtb"), *args],
            cwd=SDK,
            env={**os.environ, "PYTHONPATH": str(SDK)},
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        self.addCleanup(runner.communicate)
        self.addCleanup(runner.kill)
        return runner

    def wait_for_gone(self) -> None:
        """Fail unless every server ends, whoever is to reap it."""

        def runs(pid: str) -> bool:
            try:
                return not re.search(r"\) [ZX] ", Path("/proc", pid, "stat").read_text())
            except OSError:
                return False

        until = time.monotonic() + PATIENCE
        while any(runs(each.name) for each in self.pids.iterdir()):
            self.assertLess(time.monotonic(), until, "a server outlives the runner")
            time.sleep(0.01)

    def test_a_trace_without_a_reply_or_with_what_is_unknown_ends_by_its_name(self) -> None:
        self.place("a/mute", trace(CONNECT), "mute")
        self.place("a/unknown", trace({**CONNECT, "op": "listen"}))
        self.place("a/added", trace({**CONNECT, "deadline": 1}))
        self.place("a/later", trace(CONNECT, version=7))
        self.place("b/undescribed", trace(CALL))
        self.place("b/unnamed", trace({**CALL, "name": "other"}))
        self.place("b/misread", trace({**CALL, "args_value": {"n": "b"}}))
        for name in ["b/unnamed", "b/misread"]:
            (self.at(name) / "bundles").mkdir()
            text = described(call("named", Base.Text, n=Base.Text))
            (self.at(name) / "bundles" / "web-1.0.json").write_text(text)
        runner = self.started("--reply-ms", "300")
        printed = runner.communicate(timeout=PATIENCE)[0]
        self.assertEqual(runner.returncode, 1, printed)
        op = "the call at line 7 has no outcome: "
        silent = "the connect at line 7 has no outcome: the server was silent for too long"
        for name, why in {
            "a/mute": silent,
            "a/unknown": "an operation is of no kind this runner makes: listen",
            "a/added": "an operation connect is no object of the keys op, line, role, bundle, bind,"
            " expected alone",
            "a/later": "the trace is not adtb-trace version 6",
            "b/undescribed": f"{op}the trace describes no bundle web-1.0",
            "b/unnamed": f"{op}the ordinal 1 is named, not other",
            "b/misread": f"{op}the arguments read {{'n': 'a'}}, not {{'n': 'b'}}",
        }.items():
            with self.subTest(name):
                self.assertIn(f"{self.at(name)}: {why}", printed.splitlines())
                self.assertFalse((self.at(name) / OBSERVED).exists())
        self.assertIn("4 servers started, 4 reaped", printed)
        self.assertIn("2 files of code generated, 0 calls made by it", printed)
        self.assertEqual(len(list((self.path / "traces" / GENERATED).iterdir())), 2)
        self.wait_for_gone()

    def test_a_replay_fails_on_a_broken_protocol_and_on_a_slow_operation_not_listed(self) -> None:
        close = {"op": "close", "line": 9, "role": "owner", "bundle": None}
        self.place("good", trace(CONNECT))
        self.place("early", trace(CONNECT), "early")
        self.place("late", trace(CONNECT), "late")
        self.place("closed", trace(CONNECT, close), "late")
        self.place("listed", trace(CONNECT, case="listed", slow={"7": "the server waits"}))
        # The handshake derives a key over 4096 rounds, so no connect takes under 1 ms.
        runner = self.started("--slow-ms", "1")
        printed = runner.communicate(timeout=PATIENCE)[0]
        self.assertEqual(runner.returncode, 1, printed)
        lines = printed.splitlines()
        broke = "the server sent ROWS where none is due"
        self.assertEqual(
            [line for line in lines if line.startswith(str(self.path))],
            [
                f"{self.at('closed')}: the close at line 9 has no outcome: {broke}",
                f"{self.at('early')}: the connect at line 7 has no outcome: {broke}",
                f"{self.at('late')}: {broke}",
            ],
            printed,
        )
        slow = [line for line in lines if re.search(r" took \d+\.\d s: ", line)]
        listed = r"replay python: slow: listed: the connect at line 7 .*: the server waits"
        self.assertTrue(any(re.fullmatch(listed, line) for line in slow), printed)
        problems = [line for line in slow if not line.startswith("replay python: ")]
        self.assertFalse(any(line.startswith("listed: ") for line in problems), printed)
        unlisted = r"c: the connect at line 7 .*: replay-slow\.txt does not list it"
        self.assertTrue(any(re.fullmatch(unlisted, line) for line in problems), printed)
        for name in ["good", "early", "late", "closed"]:
            self.assertEqual((self.at(name) / OBSERVED).exists(), name == "good", name)
        self.wait_for_gone()

    def test_only_a_request_the_client_refuses_to_send_is_unsent(self) -> None:
        def answer(asked: Asked) -> bytes:
            if asked.kind != Sent.CALL_TEXT:
                return b""
            result = frame(Got.RESULT_TYPE, asked.stream, b"\x08\0")
            row = frame(Got.ROWS, asked.stream, b"\1\1a")
            return result + row + frame(Got.END, asked.stream, end(1))

        def text(text: str) -> Text:
            return Text(
                kind="text",
                line=7,
                role="web",
                bundle=None,
                observed=True,
                txn=None,
                request=None,
                cancel=False,
                text=text,
            )

        (self.path / "trace.json").write_text(json.dumps(trace()))
        with Fake(answer) as fake:
            conns = Conns(fake.path, read_trace(self.path / "trace.json"), {}, PATIENCE)
            conns._open["web", None] = fake.connect()
            self.assertEqual(conns.made(text("\ud800")), {"outcome": "unsent"})
            self.assertEqual(conns.sent, set())
            refuses = mock.patch.object(adtb.Client, "encode", side_effect=adtb.EncodeError("no"))
            with refuses, self.assertRaises(adtb.EncodeError):
                conns.made(text("t"))
            self.assertEqual(conns.sent, {"CallText"})

    def test_a_runner_asked_to_end_stops_each_server_and_removes_its_copies(self) -> None:
        self.place("one", trace(CONNECT), "mute")
        self.place("two", trace(CONNECT), "mute")
        runner = self.started("--jobs", "2")
        until = time.monotonic() + PATIENCE
        while len(list(self.pids.iterdir())) < 2:
            self.assertLess(time.monotonic(), until, "two servers start")
            time.sleep(0.01)
        runner.send_signal(signal.SIGTERM)
        runner.communicate(timeout=PATIENCE)
        self.wait_for_gone()
        temporary = Path(tempfile.gettempdir())
        self.assertEqual(list(temporary.glob(f"adtb-py-{runner.pid}-*")), [])
