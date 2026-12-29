import tempfile
import unittest
from collections.abc import Callable
from dataclasses import replace
from pathlib import Path
from typing import Any, ClassVar

import adtb
from adtb import Base, SetType
from adtb.gen import generate
from adtb.messages import Got, Sent

from ..described import call, described
from ..fake import Asked, Fake, end, frame
from ..imported import imported

CLIENT_ID = bytes([7]) * 16
CUT = bytes.fromhex("01 01 0700000000000000 0900000000000000 0500000000000000 00 01 01 00")
"""What an End holds after its row count that says not every row was sent."""
ROW = frame(Got.ROWS, 1, bytes.fromhex("01 01 61"))
NUMBER = frame(Got.ROWS, 1, bytes.fromhex("01 05 00 00 00 00 00 00 00"))


def cut(rows: int) -> bytes:
    return frame(Got.END, 1, rows.to_bytes(8, "little") + CUT)


def replied(*frames: bytes) -> Callable[[Asked], bytes]:
    """Returns what answers a Call with `frames` and a Ping with its Pong."""

    def answer(asked: Asked) -> bytes:
        if asked.kind == Sent.PING:
            return frame(Got.PONG, 0, asked.body)
        return b"".join(frames) if asked.kind == Sent.CALL else b""

    return answer


class CallTest(unittest.TestCase):
    code: ClassVar[Any]
    """The code generated for a bundle of two calls."""

    @classmethod
    def setUpClass(cls) -> None:
        text = described(
            call("names", SetType(Base.Text)),
            call("count", Base.I64, n=Base.Text, at=Base.I64),
        )
        with tempfile.TemporaryDirectory(prefix="adtb-py-") as directory:
            path = Path(directory, "web.py")
            path.write_text(generate(text))
            cls.code = imported(path)

    def bound(self, fake: Fake) -> adtb.Client:
        return fake.connect(binding=self.code.BINDING, client_id=CLIENT_ID)

    def sent(self, fake: Fake) -> list[str]:
        return [a.body.hex() for a in fake.asked if a.kind == Sent.CALL]

    def test_a_call_sends_its_ordinal_and_arguments_and_returns_its_results_value(self) -> None:
        with Fake(replied(NUMBER, frame(Got.END, 1, end(1)))) as fake:
            made = self.code.count.of(at=-1, n="a")
            returned = self.bound(fake).run(made, priority=3)
            self.assertEqual(returned.value, 5)
            self.assertEqual((returned.end.commit, returned.end.attempts), (adtb.Position(7, 9, 5), 1))
        args = "0a 0161 ffffffffffffffff 01 09 01 03"
        self.assertEqual(self.sent(fake), [("02 00 0000000100000000" + args).replace(" ", "")])
        rows = frame(Got.ROWS, 1, bytes.fromhex("02 0162 0161"))
        with Fake(replied(rows, frame(Got.END, 1, end(2)))) as fake:
            self.assertEqual(self.code.names(self.bound(fake)).value, ["b", "a"])

    def test_a_cancel_follows_a_started_call_in_the_same_write(self) -> None:
        with Fake(replied(ROW, frame(Got.END, 1, end(1)))) as fake:
            pending = self.bound(fake).start(self.code.names.of(), cancelled=True)
            self.assertEqual(pending.result().value, ["a"])
        self.assertEqual(fake.kinds(Sent.CREDIT), [Sent.HELLO, Sent.CALL, Sent.CANCEL])

    def test_a_call_under_a_request_number_is_the_same_request_each_time_it_is_sent(self) -> None:
        with Fake(replied(ROW, frame(Got.END, 1, end(1)))) as fake:
            c = self.bound(fake)
            request = c.request(adtb.Numbers(41), self.code.names.of())
            self.assertEqual(request.number, 42)
            self.assertEqual(c.send(request).value, ["a"])
            self.assertEqual(self.bound(fake).send(request).value, ["a"])
        numbered = "01 00 0000000100000000 00 01 02 08 2a00000000000000"
        self.assertEqual(self.sent(fake), [numbered.replace(" ", "")] * 2)

    def test_a_result_cut_off_is_no_value_and_leaves_the_connection_open(self) -> None:
        count = self.code.count.of(n="a", at=1)
        for made, rows, frames in [
            (self.code.names.of(), ["a"], [ROW, cut(1)]),
            (count, [], [cut(0)]),
            (count, [5], [NUMBER, cut(1)]),
        ]:
            with self.subTest(rows), Fake(replied(*frames)) as fake:
                c = self.bound(fake)
                with self.assertRaises(adtb.IncompleteError) as caught:
                    c.run(made)
                error = caught.exception
                self.assertEqual((error.rows, error.unsettled), (rows, False))
                self.assertEqual(error.end.commit, adtb.Position(7, 9, 5))
                c.ping()

    def test_a_result_that_is_no_set_of_another_number_of_elements_is_malformed(self) -> None:
        for frames in [[frame(Got.END, 1, end(0))], [NUMBER, NUMBER, frame(Got.END, 1, end(2))]]:
            with Fake(replied(*frames)) as fake:
                c = self.bound(fake)
                with self.assertRaises(adtb.MalformedError):
                    self.code.count(c, n="a", at=1)
                self.assertTrue(c.closed)

    def test_an_argument_of_another_type_is_refused_by_name_and_nothing_is_sent(self) -> None:
        with Fake() as fake:
            c = self.bound(fake)
            with self.assertRaises(adtb.EncodeError) as caught:
                self.code.count(c, n="a", at="secret")
            self.assertTrue(str(caught.exception).startswith("the parameter at: an I64 is no"))
            self.assertNotIn("secret", str(caught.exception))
            with self.assertRaises(TypeError):
                self.code.count(c, n="a")
        self.assertEqual(self.sent(fake), [])

    def test_a_call_is_refused_unsent_on_a_connection_of_another_bundle(self) -> None:
        own = self.code.BINDING
        others = [
            None,
            replace(own, bundle="web-1.1"),
            replace(own, pins=replace(own.pins, position=8)),
            replace(own, pins=replace(own.pins, hash=bytes(32))),
            replace(own, catalog=own.pins),
        ]
        for other in others:
            with self.subTest(other), Fake() as fake:
                c = fake.connect(binding=other, client_id=CLIENT_ID)
                numbers = adtb.Numbers(0)
                for ask in (c.run, c.start, lambda made: c.request(numbers, made)):
                    with self.assertRaises(adtb.EncodeError) as caught:
                        ask(self.code.names.of())
                    self.assertIn("does not bind the bundle of the call", str(caught.exception))
                self.assertEqual(numbers.draw(), 1)
            self.assertEqual(fake.kinds(), [Sent.HELLO])
