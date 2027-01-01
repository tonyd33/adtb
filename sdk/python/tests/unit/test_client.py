import threading
import time
import unittest
from collections.abc import Callable
from typing import Any
from unittest import mock

import adtb
from adtb import Base, Param, SetType
from adtb.messages import Got, Sent

from ..fake import (
    END,
    GREETING,
    PATIENCE,
    TXN,
    Answer,
    Asked,
    Fake,
    challenge,
    end,
    frame,
    ready,
)

TEXTS = SetType(Base.Text)
CLIENT_ID = bytes([7]) * 16


def held(value: str) -> bytes:
    """Returns the body of an Error or a Push of the encoding `value`."""
    data = bytes.fromhex(value)
    return bytes([len(data)]) + data


SERIALIZATION = held("31 3b 2a00000000000000 00")
SHUTDOWN = held("31 e103")
STORAGE = held("33 6b 0178")
MALFORMED = held("33 68 00")
QUARANTINED = held("33 69 0178")
CANCELLED = held("32 4e")

NOTICES = [
    "6d 03776562 0100000000000000",
    "6e 0100000000000000",
    "6f 027363 04476f6c64",
    "70 03776562",
    "71 03776562 0700000000000000",
    "72 03776562",
]
"""A value of each constructor of the prelude's `Notice`."""


def pong(asked: Asked) -> bytes:
    return frame(Got.PONG, 0, asked.body) if asked.kind == Sent.PING else b""


def replies(by_kind: dict[Sent, bytes]) -> Answer:
    """Returns what answers each kind with its reply on stream 1, and a Ping with its Pong."""
    return lambda asked: by_kind.get(Sent(asked.kind), pong(asked))


class ClientTest(unittest.TestCase):
    def test_the_hello_is_the_one_the_specification_lays_out_and_ready_is_read(self) -> None:
        with Fake() as fake:
            c = fake.connect(client_name="t", database="d")
            self.assertEqual(
                c.ready,
                adtb.Ready(
                    max_frame=16384,
                    max_streams=8,
                    connection=1,
                    server="fake",
                    edition="2026-10",
                    lease_until=None,
                    stream_idle=adtb.Duration(30_000_000),
                    txn_limit=None,
                    idle_limit=None,
                ),
            )
        hello = (
            "0300 0000 0300 0000 00 00 00000100" + "00" * 16 + "0174 0164 00"
            "04 70656572 03 776562 00 01 01 08 07 323032362d3130"
        )
        self.assertEqual(fake.asked, [Asked(Sent.HELLO, 0, bytes.fromhex(hello))])
        binding = adtb.Binding(
            "w-1", adtb.Version(12, b"\1" * 32), "2026-10", adtb.Version(3, b"\2" * 32)
        )
        with Fake() as fake:
            fake.connect(client_name="t", database="d", binding=binding, client_id=CLIENT_ID)
        bound = (
            "0300 0000 0300 0000 00 00 00000100" + "07" * 16 + "0174 0164 01 03 772d31"
            "0c00000000000000" + "01" * 32 + "01 0300000000000000" + "02" * 32
            + "04 70656572 03 776562 00 00"
        )
        self.assertEqual(fake.asked, [Asked(Sent.HELLO, 0, bytes.fromhex(bound))])

    def test_a_refusal_states_its_code_and_reason_and_another_edition_is_refused(self) -> None:
        newer = "4.0..4.0, and the client offers 3.0..3.0: upgrade the client"
        for text, shown in (
            ("1.0..1.0", "1.0..1.0, and this client speaks 3.0: upgrade the server"),
            (newer, newer),
        ):
            refusal = bytes([1, 0, len(text)]) + text.encode()
            with Fake(hello=frame(Got.ERROR, 0, refusal)) as fake:
                with self.assertRaises(adtb.RefusedError) as caught:
                    fake.connect()
            error = caught.exception
            self.assertEqual(
                (error.code, error.reason, str(error)),
                (1, "UnsupportedProtocol", f"UnsupportedProtocol: {shown}"),
            )
        with Fake(hello=frame(Got.READY, 0, ready("2027-04"))) as fake:
            with self.assertRaises(adtb.ConnectError) as other:
                fake.connect()
            self.assertEqual(other.exception.reason, "edition")

    def test_a_push_is_dropped_between_frames_of_a_call_and_inside_a_transaction(self) -> None:
        pushes = b"".join(frame(Got.PUSH, 0, held(n)) for n in NOTICES)

        def answer(asked: Asked) -> bytes:
            on = asked.stream
            rows = frame(Got.ROWS, on, b"\1\2a", more=True) + pushes + frame(Got.ROWS, on, b"b")
            by_kind = {
                Sent.BEGIN: frame(Got.TXN_OPENED, on, TXN),
                Sent.CALL: rows + frame(Got.END, on, end(1)),
                Sent.COMMIT: frame(Got.END, on, END),
                Sent.PING: pong(asked),
            }
            return pushes + by_kind[Sent(asked.kind)] if asked.kind in by_kind else b""

        with Fake(answer, GREETING + pushes) as fake:
            c = fake.connect()
            done = c.transact(lambda txn: c.call(1, b"", TEXTS, txn=txn), attempts=1)
            self.assertEqual(done.value.rows, ["ab"])
            c.ping()
        want = [Sent.HELLO, Sent.BEGIN, Sent.CALL, Sent.COMMIT, Sent.PING]
        self.assertEqual(fake.kinds(Sent.CREDIT), want)

    def test_messages_split_at_every_byte_join_whatever_streams_they_alternate_with(self) -> None:
        def split(kind: Got, body: bytes) -> bytes:
            parts = [frame(kind, s, bytes([b]), more=True) for b in body for s in (1, 2)]
            return b"".join(parts) + frame(kind, 1, b"") + frame(kind, 2, b"")

        def answer(asked: Asked) -> bytes:
            if asked.kind != Sent.CALL_TEXT or asked.stream != 2:
                return b""
            rows = split(Got.RESULT_TYPE, b"\x08\0") + split(Got.ROWS, b"\1\x14" + b"x" * 20)
            return rows + frame(Got.END, 1, end(1)) + frame(Got.END, 2, end(1))

        with Fake(answer) as fake:
            c = fake.connect()
            for pending in [c.start_text("t"), c.start_text("t")]:
                want = [adtb.TextResult(Base.Text, False, ["x" * 20])]
                self.assertEqual(pending.result().results, want)

    def test_a_reply_that_ends_inside_a_message_returns_whole_messages_alone(self) -> None:
        rows = frame(Got.ROWS, 1, b"\1\2ab") + frame(Got.ROWS, 1, b"\1\4a", more=True)
        cut = bytes.fromhex("0100000000000000 01 00 00 01 01 00")
        with Fake(replies({Sent.CALL: rows + frame(Got.END, 1, cut)})) as fake:
            c = fake.connect()
            reply = c.call(1, b"", TEXTS)
            self.assertEqual((reply.rows, reply.end.incomplete), (["ab"], True))
            c.ping()

    def test_a_result_that_is_no_set_has_one_element(self) -> None:
        one = frame(Got.ROWS, 1, b"\1\5")
        for rows, count in [(b"", 0), (one * 2, 2)]:
            with Fake(replies({Sent.CALL: rows + frame(Got.END, 1, end(count))})) as fake:
                with self.assertRaises(adtb.MalformedError):
                    fake.connect().call(1, b"", Base.I8)
        with Fake(replies({Sent.CALL: one + frame(Got.END, 1, end(1))})) as fake:
            self.assertEqual(fake.connect().call(1, b"", Base.I8).rows, [5])

    def test_ad_hoc_text_reads_each_result_by_its_own_type(self) -> None:
        reply = b"".join(
            [
                frame(Got.RESULT_TYPE, 1, b"\x08\1"),
                frame(Got.ROWS, 1, b"\1\1b"),
                frame(Got.ROWS, 1, b"\1\1a"),
                frame(Got.RESULT_TYPE, 1, b"\4\0"),
                frame(Got.END, 1, end(2)),
            ]
        )
        with Fake(replies({Sent.CALL_TEXT: reply})) as fake:
            got = fake.connect(credit=16384).text("t", [Param("p", Base.I8, 5)])
        want = [adtb.TextResult(Base.Text, True, ["b", "a"]), adtb.TextResult(Base.I64, False, [])]
        self.assertEqual(got.results, want)
        self.assertEqual((got.end.commit, got.end.attempts), (adtb.Position(7, 9, 5), 1))
        sent = next(a for a in fake.asked if a.kind == Sent.CALL_TEXT)
        want_sent = bytes.fromhex("0174 00 0040000000000000 00 01 0170 01 05")
        self.assertEqual(sent.body, want_sent)

    def test_each_option_is_sent_under_its_key(self) -> None:
        at, limit = adtb.Instant(1), adtb.Duration(2)
        eight = "00" * 7
        shared = f"08 01{eight}"
        with Fake() as fake:
            c = fake.connect()
            after = adtb.Position(3, 4, 5)
            c.start_call(
                1,
                b"\7",
                TEXTS,
                deadline=at,
                trace="t",
                principal=b"\5",
                durability="quorum",
                after=after,
                limit=limit,
                priority=9,
                retry=300,
            )
            c.start_text("t", txn=6, deadline=at, durability=None)
            self.wait_for(fake, 3)
        opened = frame(Got.TXN_OPENED, 1, TXN)
        with Fake(replies({Sent.BEGIN: opened})) as begun:
            txn = begun.connect().begin(
                read_only=True,
                deadline=at,
                principal=b"\5",
                durability="local",
                after=after,
                deferrable=True,
                limit=limit,
                priority=9,
            )
            self.assertEqual(txn, 42)
        head = "00 0000000100000000"
        position = f"18 03{eight} 04{eight} 05{eight}"
        want = [
            f"01 {head} 01 07 08 03 {shared} 04 02 0174 05 01 05 06 01 01 07 {position}"
            f"08 08 02{eight} 09 01 09 0a 02 ac02",
            f"0174 {head} 02 01 08 06{eight} 03 {shared} 00",
            f"08 01 00 02 {shared} 03 01 05 04 01 00 05 {position} 06 00 07 08 02{eight} 08 01 09",
        ]
        for asked, body in zip(fake.asked[1:] + begun.asked[1:], want, strict=True):
            self.assertEqual(asked.body.hex(), bytes.fromhex(body).hex())

    def wait_for(self, fake: Fake, asked: int) -> None:
        until = time.monotonic() + PATIENCE
        while len(fake.asked) < asked:
            self.assertLess(time.monotonic(), until, "the frames arrive")
            time.sleep(0.001)

    def test_each_data_frames_bytes_are_granted_back_while_its_stream_is_open(self) -> None:
        rows = frame(Got.ROWS, 1, b"\1\2aa")
        by_kind = {Sent.CALL: rows, Sent.CREDIT: frame(Got.END, 1, end(1))}
        with Fake(replies(by_kind)) as fake:
            self.assertEqual(fake.connect().call(1, b"", TEXTS).rows, ["aa"])
        credits = [a for a in fake.asked if a.kind == Sent.CREDIT]
        self.assertEqual(credits, [Asked(Sent.CREDIT, 1, b"\4\0\0\0")])

    def test_cancel_follows_its_request_at_once_or_later_and_never_its_reply(self) -> None:
        def answer(asked: Asked) -> bytes:
            return frame(Got.ERROR, asked.stream, CANCELLED) if asked.kind == Sent.CANCEL else b""

        with Fake(answer) as fake:
            c = fake.connect()
            together = c.start_call(1, b"", TEXTS, cancelled=True)
            later = c.start_text("t")
            later.cancel()
            for pending in (together, later):
                with self.assertRaises(adtb.ServerError) as caught:
                    pending.result()
                self.assertEqual(caught.exception.reason, "Cancelled")
                pending.cancel()
        self.assertEqual(
            [(a.kind, a.stream) for a in fake.asked[1:]],
            [(Sent.CALL, 1), (Sent.CANCEL, 1), (Sent.CALL_TEXT, 2), (Sent.CANCEL, 2)],
        )

    def test_a_failure_says_whether_the_request_it_ended_may_have_committed(self) -> None:
        def failed(reply: bytes | None, **options: Any) -> list[adtb.AdtbError]:
            out = []
            with Fake(lambda a: reply if a.kind == Sent.COMMIT else b"") as fake:
                c = fake.connect(**options)
                for _ in range(2):
                    with self.assertRaises(adtb.AdtbError) as caught:
                        c.commit(42)
                    out.append(caught.exception)
            return out

        lost, unwritten = failed(None)
        assert isinstance(lost, adtb.ConnectionLostError)
        self.assertEqual((lost.reason, lost.unsettled), ("closed", True))
        assert isinstance(unwritten, adtb.UnwrittenError)
        self.assertEqual((unwritten.unsettled, unwritten.__cause__), (False, lost))
        silent, _ = failed(b"", timeout=0.05)
        assert isinstance(silent, adtb.ConnectionLostError)
        self.assertEqual((silent.reason, silent.unsettled), ("timeout", True))
        ended, _ = failed(frame(Got.ERROR, 0, held("33 68 00")))
        self.assertTrue(ended.unsettled)
        assert isinstance(ended.__cause__, adtb.ServerError)
        self.assertEqual(ended.__cause__.reason, "Malformed")
        stopped = failed(frame(Got.ERROR, 1, STORAGE))[0]
        self.assertTrue(isinstance(stopped, adtb.ServerError) and stopped.unsettled)
        for known in (SHUTDOWN, CANCELLED, SERIALIZATION, MALFORMED, QUARANTINED):
            first = failed(frame(Got.ERROR, 1, known))[0]
            self.assertTrue(isinstance(first, adtb.ServerError) and not first.unsettled, first)

    def test_a_request_on_a_connection_the_server_closed_while_idle_is_unwritten(self) -> None:
        with Fake(lambda _: None) as fake:
            c = fake.connect()
            c._connection.push(lambda p: p.outgoing.extend(frame(Got.PONG, 0, b"")))
            fake._threads[-1].join(PATIENCE)
            with self.assertRaises(adtb.UnwrittenError) as caught:
                c.commit(42)
            self.assertFalse(caught.exception.unsettled)

    def transacted(
        self, calls: list[bytes], commits: list[bytes], attempts: int = 3
    ) -> tuple[adtb.Committed[int] | adtb.ServerError, str]:
        """Run a transaction of one call, each Call and Commit answered by its next reply."""
        left = {Sent.CALL: calls, Sent.COMMIT: commits}

        def answer(asked: Asked) -> bytes:
            kind = Sent(asked.kind)
            if kind == Sent.BEGIN:
                return frame(Got.TXN_OPENED, asked.stream, TXN)
            body = left[kind].pop(0) if kind in left else END
            return frame(Got.END if body == END else Got.ERROR, asked.stream, body)

        with Fake(answer) as fake:
            c = fake.connect()

            def run(txn: int) -> int:
                c.call(1, b"", TEXTS, txn=txn)
                return txn

            done: adtb.Committed[int] | adtb.ServerError
            try:
                done = c.transact(run, attempts=attempts)
            except adtb.ServerError as e:
                done = e
        letters = {Sent.BEGIN: "b", Sent.CALL: "c", Sent.COMMIT: "C", Sent.ROLLBACK: "r"}
        return done, "".join(letters.get(k, "") for k in fake.kinds())

    def test_a_transaction_runs_again_on_serialization_alone_up_to_its_attempts(self) -> None:
        done, sent = self.transacted([END, SERIALIZATION, END], [SERIALIZATION, END])
        assert isinstance(done, adtb.Committed)
        self.assertEqual((done.value, done.attempts, sent), (42, 3, "bcCbcbcC"))
        spent, sent = self.transacted([END] * 3, [SERIALIZATION] * 3)
        assert isinstance(spent, adtb.ServerError)
        self.assertEqual((spent.is_serialization, sent), (True, "bcCbcCbcC"))
        refused, sent = self.transacted([CANCELLED], [])
        assert isinstance(refused, adtb.ServerError)
        self.assertEqual((refused.reason, sent), ("Cancelled", "bcr"))

    def test_a_functions_own_exception_rolls_its_transaction_back_and_is_raised(self) -> None:
        def answer(asked: Asked) -> bytes:
            if asked.kind == Sent.BEGIN:
                return frame(Got.TXN_OPENED, asked.stream, TXN)
            return frame(Got.END, asked.stream, END)

        for own in (ValueError("the caller's"), KeyboardInterrupt()):
            with Fake(answer) as fake:
                c = fake.connect()
                with self.assertRaises(type(own)) as caught:
                    c.transact(mock.Mock(side_effect=own), attempts=2)
                self.assertIs(caught.exception, own)
            self.assertEqual(fake.kinds(), [Sent.HELLO, Sent.BEGIN, Sent.ROLLBACK])

    def test_a_commit_a_shutdown_stopped_is_known_not_to_have_committed(self) -> None:
        def answer(asked: Asked) -> bytes:
            if asked.kind == Sent.BEGIN:
                return frame(Got.TXN_OPENED, asked.stream, TXN)
            return frame(Got.ERROR, asked.stream, SHUTDOWN)

        with Fake(answer) as fake:
            c = fake.connect(client_id=CLIENT_ID)
            with self.assertRaises(adtb.ServerError) as caught:
                c.transact(lambda _: 1, attempts=3, numbers=adtb.Numbers(811))
        self.assertEqual(caught.exception.reason, "Shutdown")

    def test_a_commit_whose_outcome_is_unknown_is_sent_again_unchanged(self) -> None:
        for lost in (None, STORAGE):
            with self.subTest(lost=lost):
                self.resent(lost)

    def resent(self, lost: bytes | None) -> None:
        """Lose the outcome of a Commit by the Error `lost` or a close, and send it again."""
        commits: list[bytes] = []

        def answer(asked: Asked) -> bytes | None:
            if asked.kind == Sent.BEGIN:
                return frame(Got.TXN_OPENED, asked.stream, TXN)
            commits.append(asked.body)
            if len(commits) > 1:
                return frame(Got.END, asked.stream, END)
            return None if lost is None else frame(Got.ERROR, asked.stream, lost)

        with Fake(answer) as fake:
            c = fake.connect(client_id=CLIENT_ID)
            with self.assertRaises(adtb.UnsettledError) as caught:
                c.transact(lambda _: 1, attempts=3, numbers=adtb.Numbers(811))
            self.assertEqual(caught.exception.request.number, 812)
            again = fake.connect(client_id=CLIENT_ID)
            self.assertEqual(again.send(caught.exception.request).commit, adtb.Position(7, 9, 5))
            with self.assertRaises(adtb.EncodeError):
                fake.connect(client_id=bytes([8]) * 16).send(caught.exception.request)
        body = bytes.fromhex("2a00000000000000 01 01 08 2c03000000000000")
        self.assertEqual(commits, [body, body])

    def test_a_request_number_needs_a_client_id_and_a_transactions_call_takes_none(self) -> None:
        with Fake() as fake:
            plain, c = fake.connect(), fake.connect(client_id=CLIENT_ID)
            numbers = adtb.Numbers(0)
            cases: list[Callable[[], object]] = [
                lambda: plain.text_request(numbers, "t"),
                lambda: c.text_request(numbers, "t", txn=42),
                lambda: c.text("t", txn=42, durability="local"),
                lambda: c.text("t", txn=42, principal=b""),
                lambda: c.text("t", txn=42, after=adtb.Position(1, 1, 1)),
                lambda: c.call(1, b"", TEXTS, txn=42, retry=1),
                lambda: c.text("t", request=1),  # type: ignore[call-arg]
                lambda: adtb.Numbers((1 << 64) - 1).draw(),
            ]
            for case in cases:
                self.assertRaises(adtb.EncodeError, case)
        self.assertEqual(fake.kinds(), [Sent.HELLO] * 2)

    def test_a_with_block_says_goodbye_unless_it_raised_or_the_connection_ended(self) -> None:
        def answer(asked: Asked) -> bytes | None:
            return None if asked.kind == Sent.GOODBYE else pong(asked)

        with Fake(answer) as fake:
            with fake.connect() as c:
                c.ping()
            self.assertTrue(c.closed)
            self.assertRaises(adtb.UnwrittenError, c.ping)
            with self.assertRaises(ValueError), fake.connect():
                raise ValueError
            with fake.connect() as ended:
                ended.close()
        want = [Sent.HELLO, Sent.PING, Sent.GOODBYE, Sent.HELLO, Sent.HELLO]
        self.assertEqual(fake.kinds(), want)

    def test_a_server_that_goes_on_before_its_challenge_is_answered_is_malformed(self) -> None:
        with Fake(hello=lambda hello: challenge(hello) * 3) as fake:
            with self.assertRaises(adtb.MalformedError):
                fake.connect(auth=adtb.Password("p"))
        self.assertEqual(fake.kinds(), [Sent.HELLO])

    def test_a_frame_as_large_as_the_hello_accepts_is_taken_in_the_write_of_ready(self) -> None:
        def push(size: int) -> bytes:
            text = b"\x70" + adtb.wire.written(lambda w: w.text("x" * size))
            return frame(Got.PUSH, 0, adtb.wire.written(lambda w: w.blob(text)))

        with Fake(pong, GREETING + push(20_000) + push(60_000)) as fake:
            fake.connect().ping()
        with Fake(pong, GREETING + push(70_000)) as fake:
            with self.assertRaises(adtb.AdtbError) as caught:
                fake.connect().ping()
            error = caught.exception
            self.assertIsInstance(error.__cause__ or error, adtb.MalformedError)


class ThreadsTest(unittest.TestCase):
    def test_threads_share_a_connection_and_each_gets_its_own_reply(self) -> None:
        # The replies come in the reverse of the order asked, each batch once all of it is asked.
        batch: list[Asked] = []

        def answer(asked: Asked) -> bytes:
            if asked.kind != Sent.CALL:
                return b""
            batch.append(asked)
            if len(batch) < 8:
                return b""
            out = [
                frame(Got.ROWS, a.stream, b"\1" + a.body[-2:-1]) + frame(Got.END, a.stream, end(1))
                for a in reversed(batch)
            ]
            batch.clear()
            return b"".join(out)

        got: list[bool] = []

        def ask(c: adtb.Client, own: int) -> None:
            for _ in range(50):
                got.append(c.call(1, bytes([own]), Base.I8).rows == [own])

        with Fake(answer) as fake:
            c = fake.connect()
            threads = [threading.Thread(target=ask, args=(c, own)) for own in range(8)]
            for thread in threads:
                thread.start()
            for thread in threads:
                thread.join(PATIENCE)
        self.assertEqual(got, [True] * 400)

    def test_a_cancel_gets_through_while_another_thread_reads_an_endless_result(self) -> None:
        stopped = threading.Event()
        sockets: list[Any] = []
        rows = frame(Got.ROWS, 1, b"\x64" + b"\1a" * 100) * 50

        def flood(fake: Fake) -> None:
            while not stopped.is_set():
                fake._sockets[0].sendall(rows)
            fake._sockets[0].sendall(frame(Got.ERROR, 1, CANCELLED))

        def answer(asked: Asked) -> bytes:
            if asked.kind == Sent.CALL:
                sockets.append(threading.Thread(target=flood, args=(fake,)))
                sockets[0].start()
            if asked.kind == Sent.CANCEL:
                stopped.set()
            return b""

        with Fake(answer) as fake:
            pending = fake.connect().start_call(1, b"", TEXTS)
            read: list[BaseException] = []

            def wait() -> None:
                try:
                    pending.result()
                except adtb.AdtbError as e:
                    read.append(e)

            reader = threading.Thread(target=wait)
            reader.start()
            until = time.monotonic() + PATIENCE
            while Sent.CREDIT not in fake.kinds() and time.monotonic() < until:
                time.sleep(0.001)
            pending.cancel()
            try:
                self.assertTrue(stopped.wait(PATIENCE), "the Cancel arrives")
                reader.join(PATIENCE)
                self.assertEqual([str(e) for e in read], ["Rejected { Cancelled }"])
            finally:
                stopped.set()
                sockets[0].join(PATIENCE)

    def test_closing_wakes_every_thread_that_waits(self) -> None:
        with Fake() as fake:
            c = fake.connect()
            failed: list[adtb.AdtbError] = []

            def wait(pending: adtb.Pending[Any]) -> None:
                try:
                    pending.result()
                except adtb.AdtbError as e:
                    failed.append(e)

            threads = [threading.Thread(target=wait, args=(c.start_text("t"),)) for _ in range(4)]
            for thread in threads:
                thread.start()
            c.close()
            for thread in threads:
                thread.join(PATIENCE)
        self.assertEqual([type(e) for e in failed], [adtb.ConnectionLostError] * 4)

    def test_a_request_larger_than_the_socket_takes_is_written_while_replies_are_read(self) -> None:
        # The server stops reading until the client took a reply larger than both sockets hold.
        size = 1 << 23
        rows = frame(Got.ROWS, 1, b"\1" + adtb.wire.written(lambda w: w.blob(bytes(16000))))
        count = size // 16000

        def answer(asked: Asked) -> bytes:
            if asked.kind == Sent.CALL and asked.stream == 1:
                return rows * count + frame(Got.END, 1, end(count))
            if asked.kind == Sent.CALL and len(asked.body) < 16384:
                return frame(Got.END, 2, END)
            return b""

        with Fake(answer) as fake:
            c = fake.connect()
            first = c.start_call(1, b"", SetType(Base.Bytes))
            second = c.start_call(1, bytes(size), TEXTS)
            self.assertEqual(second.result().rows, [])
            self.assertEqual(len(first.result().rows), count)


class ClockTest(unittest.TestCase):
    """The wait for a server, on a clock that only the test moves."""

    def setUp(self) -> None:
        self.now = 1000.0
        self.reads = 0
        patch = mock.patch("adtb.connection.monotonic", self.clock)
        patch.start()
        self.addCleanup(patch.stop)

    def clock(self) -> float:
        self.reads += 1
        return self.now

    def test_the_wait_starts_anew_with_each_byte_and_with_nothing_else(self) -> None:
        moves: list[float] = []

        def answer(asked: Asked) -> bytes:
            # Each Credit says that the client took the Rows before it.
            if asked.kind == Sent.CREDIT and len(moves) < 3:
                moves.append(60)
                self.now += 60
            elif asked.kind != Sent.CALL:
                return b""
            return frame(Got.ROWS, 1, b"\1\1a") if len(moves) < 3 else frame(Got.END, 1, end(3))

        with Fake(answer) as fake:
            c = fake.connect(timeout=100)
            self.assertEqual(c.call(1, b"", TEXTS).rows, ["a"] * 3)
        self.assertEqual(moves, [60] * 3)

    def test_a_silent_server_is_given_up_whatever_is_sent_to_it(self) -> None:
        with Fake() as fake:
            c = fake.connect(timeout=100)
            first = c.start_text("t")
            failed: list[adtb.AdtbError] = []

            def wait() -> None:
                try:
                    first.result()
                except adtb.AdtbError as e:
                    failed.append(e)

            waits = threading.Thread(target=wait)
            waits.start()
            until = time.monotonic() + PATIENCE
            while not c._connection._gate.locked() and time.monotonic() < until:
                time.sleep(0.001)
            for _ in range(3):
                self.now += 33
                reads = self.reads
                c.start_text("t").cancel()
                while self.reads == reads and time.monotonic() < until:
                    time.sleep(0.001)
                self.assertGreater(self.reads, reads, "the thread that waits looks at the clock")
                self.assertEqual(failed, [])
            self.now += 1
            c._connection.push(lambda _: None)
            waits.join(PATIENCE)
        self.assertEqual([str(e) for e in failed], ["the server was silent for too long"])
