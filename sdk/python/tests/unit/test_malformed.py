import json
import re
import struct
import unittest
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import adtb
from adtb import Base, SetType
from adtb.messages import Got, Sent

from ..fake import END, GREETING, PATIENCE, TXN, Asked, Fake, challenge, frame, proof

ROOT = Path(__file__).parents[4]
KEYS = {"what", "section", "phases", "send", "malformed", "closes", "settled"}
UNPROVEN = bytes(46)
"""As many bytes as every server-final message has."""


@dataclass(frozen=True)
class Phase:
    """What a client waits for when a row's bytes come."""

    answers: Sent | None = None
    """The frame the bytes answer. They follow Ready in its write when it is none."""
    ask: Callable[[adtb.Client], object] = lambda _: None
    """Makes the request, one that carries a number when its kind may."""
    before: bytes = b""
    last: bytes = b""
    """What answers the frame when the bytes leave the request open."""


def _numbers() -> adtb.Numbers:
    return adtb.Numbers(0)


PHASES = {
    "peer": Phase(Sent.HELLO),
    "scram": Phase(Sent.HELLO),
    "answered": Phase(Sent.AUTH_RESPONSE),
    "idle": Phase(),
    "Call": Phase(
        Sent.CALL,
        lambda c: c.call_request(_numbers(), 1, b"", SetType(Base.Text)),
        last=frame(Got.END, 1, END),
    ),
    "CallText": Phase(
        Sent.CALL_TEXT, lambda c: c.text_request(_numbers(), "t"), last=frame(Got.END, 1, END)
    ),
    "described": Phase(
        Sent.CALL_TEXT,
        lambda c: c.text_request(_numbers(), "t"),
        before=frame(Got.RESULT_TYPE, 1, b"\x08\0"),
        last=frame(Got.END, 1, END),
    ),
    "Begin": Phase(Sent.BEGIN, adtb.Client.begin, last=frame(Got.TXN_OPENED, 1, TXN)),
    "Commit": Phase(
        Sent.COMMIT, lambda c: c.commit_request(_numbers(), 42), last=frame(Got.END, 1, END)
    ),
    "Rollback": Phase(
        Sent.ROLLBACK, lambda c: c.rollback(42), last=frame(Got.END, 1, END)
    ),
    "Ping": Phase(Sent.PING, adtb.Client.ping),
    "Goodbye": Phase(Sent.GOODBYE, adtb.Client.goodbye),
}


def spelled(send: str, final: bytes) -> bytes:
    """Returns the frame `send` spells, `final` its server's proof of the password."""
    out = b""
    for token in send.split(" "):
        match = re.fullmatch(r"((?:[0-9a-f]{2})+)(?:\*([1-9][0-9]*))?", token)
        assert match or token == "$final", f"no bytes: {token}"
        out += bytes.fromhex(match[1]) * int(match[2] or 1) if match else final
    return out


def rows() -> list[dict[str, Any]]:
    """Returns the rows of the table, failing on one this runner does not know how to send."""
    table = json.loads((ROOT / "sdk" / "malformed.json").read_text(encoding="utf-8"))
    assert table.keys() == {"rows"}
    for row in table["rows"]:
        what = row["what"]
        assert row.keys() - {"typed"} == KEYS and row.get("typed", True) is True, what
        assert row["phases"] and row["send"] and set(row["phases"]) <= PHASES.keys(), what
        assert type(row["malformed"]) is bool and type(row["closes"]) is bool, what
        assert row["settled"] is None or type(row["settled"]) is bool, what
        assert row["closes"] or not row["malformed"], what
        for send in row["send"]:
            assert "$final" not in send or row["phases"] == ["answered"], what
            data = spelled(send, UNPROVEN)
            assert len(data) == 12 + struct.unpack("<I", data[:4])[0], f"{what}: a whole frame"
    held: list[dict[str, Any]] = table["rows"]
    return held


class MalformedTest(unittest.TestCase):
    def run_row(self, row: dict[str, Any], name: str) -> None:
        phase = PHASES[name]
        scram = name in ("scram", "answered")
        final = UNPROVEN
        sent = 0

        def due() -> bytes:
            nonlocal sent
            sent += 1
            return b"".join(spelled(send, final) for send in row["send"])

        def hello(asked: Asked) -> bytes:
            nonlocal final
            if phase.answers == Sent.HELLO:
                return due()
            if phase.answers == Sent.AUTH_RESPONSE:
                final = proof("p", asked)
                return challenge(asked)
            return GREETING + (due() if phase.answers is None else b"")

        def answer(asked: Asked) -> bytes:
            if asked.kind == phase.answers and not sent:
                open_still = row["settled"] is None
                pong = frame(Got.PONG, 0, asked.body) if asked.kind == Sent.PING else b""
                return phase.before + due() + ((phase.last + pong) if open_still else b"")
            return frame(Got.PONG, 0, asked.body) if asked.kind == Sent.PING else b""

        with Fake(answer, hello) as fake:
            auth = adtb.Password("p") if scram else adtb.Peer()
            options = {"client_id": bytes([7]) * 16, "auth": auth}
            if phase.answers in (None, Sent.HELLO, Sent.AUTH_RESPONSE) and row["closes"]:
                # Bytes that follow Ready may arrive with it, and then no client is made.
                with self.assertRaises(adtb.AdtbError) as caught:
                    fake.connect(**options).ping()
                self.check(caught.exception, row)
                if phase.answers and isinstance(caught.exception, adtb.ConnectError):
                    self.assertEqual(caught.exception.reason, "scram")
            else:
                self.run_open(row, phase, fake.connect(**options))
            if row["closes"]:
                self.assertTrue(fake.closed.wait(PATIENCE), "the client closes the connection")
            self.assertEqual(sent, 1, "the bytes went out")

    def run_open(self, row: dict[str, Any], phase: Phase, c: adtb.Client) -> None:
        """Run `row` against `c`, connected, and check what is then known of its request."""
        numbered = False
        failed: adtb.AdtbError | None = None
        try:
            request = phase.ask(c)
            if isinstance(request, adtb.Request):
                numbered = True
                c.send(request)
        except adtb.AdtbError as e:
            failed = e
        if numbered:
            known = failed is None or not failed.unsettled
            self.assertEqual(known, row["settled"] is not False, failed)
        if row["settled"] is None:
            self.assertIsNone(failed)
        if phase.answers == Sent.GOODBYE:
            self.assertEqual(isinstance(failed, adtb.MalformedError), row["malformed"], failed)
        if not row["closes"]:
            return c.ping()
        with self.assertRaises(adtb.AdtbError) as caught:
            c.ping()
        self.check(caught.exception, row)

    def check(self, error: BaseException, row: dict[str, Any]) -> None:
        """Check that `error`, or what ended the connection before it, is what `row` states."""
        why = error.__cause__ if isinstance(error, adtb.UnwrittenError) else error
        self.assertEqual(isinstance(why, adtb.MalformedError), row["malformed"], repr(why))

    def test_every_row_of_the_table_closes_the_connection_or_does_not_as_it_states(self) -> None:
        ran = 0
        for row in rows():
            for phase in row["phases"]:
                with self.subTest(row["what"], phase=phase):
                    self.run_row(row, phase)
                ran += 1
        self.assertGreaterEqual(ran, 1000)

    def test_the_table_sends_every_kind_in_every_phase_and_cites_its_sections(self) -> None:
        text = (ROOT / "docs" / "spec" / "wire.md").read_text(encoding="utf-8")
        listed = r"^\| 0x([0-9A-F]{2}) \| [A-Z][A-Za-z]+ \| (?:client|server|either) \|"
        kinds = {int(k, 16) for k in re.findall(listed, text, re.MULTILINE)}
        self.assertGreaterEqual(len(kinds), 30)
        reached = set()
        for row in rows():
            section = row["section"]
            heading = f"### {section} " if "." in section else f"## {section}. "
            if section == "primitives":
                heading = "Byte layouts below use these primitives"
            self.assertIn(f"\n{heading}", text, row["what"])
            for send in row["send"]:
                kind = spelled(send, UNPROVEN)[8]
                reached |= {(kind, phase) for phase in row["phases"]}
        missing = {(kind, phase) for kind in kinds for phase in PHASES} - reached
        self.assertEqual(missing, set())
