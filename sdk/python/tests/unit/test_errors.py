import enum
import unittest
from collections.abc import Callable
from decimal import Decimal
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any

import adtb
from adtb import Base, Ctor, Field, Key, Param, Record, RecordType, SetType, Some, SumType, Type
from adtb.messages import Got
from adtb.wiretype import type_of_json

from ..fake import Fake, frame, ready
from ..held import silent
from ..values import BOOL, UNIT, option

WORD = "hunter2"
DIGITS = "86420975"
SPLIT = f"café-{WORD}"
"""The word in text that is not in NFC."""

NAMED = enum.Enum("NAMED", [(WORD, DIGITS)])  # type: ignore[misc]

HELD: list[Any] = [
    WORD,
    SPLIT,
    f"\ud800{WORD}",
    WORD.encode(),
    int(DIGITS) << 128,
    -int(DIGITS) - 0.5,
    Decimal(f"{DIGITS}.{DIGITS}"),
    Decimal(f"{DIGITS}E+{DIGITS}"),
    [WORD, WORD],
    [SPLIT],
    {WORD: WORD},
    Record({WORD: WORD}),
    Record({"a": SPLIT}, "A"),
    Record({"a": WORD}, WORD),
    Record(WORD, [WORD]),  # type: ignore[arg-type]
    Some(SPLIT),
    Key(WORD, WORD),
    Key("r", SPLIT),
    NAMED[WORD],
    adtb.Instant(WORD),  # type: ignore[arg-type]
    adtb.ZonedDateTime(adtb.DateTime(1), SPLIT, 0),
    object,
]
"""Values of no type below, or of a few, each holding what no error may."""

TYPES: list[Type] = [
    *Base,
    adtb.DecimalType(2),
    UNIT,
    BOOL,
    option(Base.I8),
    option(option(Base.Text)),
    RecordType("R", (Field("a", Base.I8),)),
    SumType("S", (Ctor(1024, "A", (Field("a", Base.Text),)), Ctor(1025, "B"))),
    SumType("E", (Ctor(1024, "A"), Ctor(1025, "B"))),
    SetType(Base.Text),
    adtb.KeyType("r", (), Base.Text),
    adtb.NewtypeType("N", Base.I64),
]


def failure(run: Callable[[], object]) -> BaseException | None:
    try:
        run()
    except Exception as e:
        return e
    return None


class ErrorsTest(unittest.TestCase):
    def quiet(self, run: Callable[[], object]) -> BaseException:
        error = failure(run)
        assert error is not None, "it fails"
        silent(self, error, WORD, DIGITS[:5])
        return error

    def test_each_class_states_whether_the_outcome_is_known(self) -> None:
        seen = {cls.__name__: cls for cls in adtb.AdtbError.__subclasses__()}
        unknown = {"MalformedError", "ConnectionLostError", "UnsettledError"}
        for name, cls in seen.items():
            if name != "ServerError":
                self.assertEqual(vars(cls)["unsettled"], name in unknown, name)
        self.assertGreaterEqual(len(seen), 10)
        with self.assertRaises(TypeError):
            type("SilentError", (adtb.AdtbError,), {})

    def test_no_error_holds_a_value_whatever_its_type(self) -> None:
        codec = adtb.EDITIONS[-1].codec
        refused = 0
        for type in TYPES:
            for value in HELD:
                with self.subTest(type, value=ascii(value)):
                    write = codec.writer(type)
                    error = failure(lambda: write(adtb.wire.Writer(), value))
                    if error is None:
                        continue
                    self.assertIsInstance(error, adtb.EncodeError)
                    silent(self, error, WORD, DIGITS[:5])
                    refused += 1
        self.assertGreaterEqual(refused, len(TYPES) * (len(HELD) - 3))

    def test_no_error_holds_what_a_request_was_given(self) -> None:
        with Fake() as fake:
            c = fake.connect(client_id=bytes([7]) * 16)
            good = Param("p", Base.Text, "a")
            given: dict[str, Callable[[Any], object]] = {
                "the text": lambda v: c.text(v),
                "a parameter's name": lambda v: c.text("t", [Param(v, Base.Text, "a")]),
                "a parameter": lambda v: c.text("t", [Param("p", Base.I8, v)]),
                "a type": lambda v: c.text("t", [Param("p", v, "a")]),
                "a type's name": lambda v: c.text("t", [Param("p", RecordType(v, ()), 1)]),
                "a scale": lambda v: c.text("t", [Param("p", adtb.DecimalType(v), 1)]),
                "an ordinal": lambda v: c.call(v, b"", Base.Text),
                "retry": lambda v: c.call(1, b"", Base.Text, retry=v),
                "trace": lambda v: c.text("t", [good], trace=v),
                "txn": lambda v: c.text("t", txn=v),
                "deadline": lambda v: c.text("t", deadline=v),
                "a deadline's micros": lambda v: c.text("t", deadline=adtb.Instant(v)),
                "durability": lambda v: c.text("t", durability=v),
                "after": lambda v: c.text("t", after=v),
                "after's lsn": lambda v: c.text("t", after=adtb.Position(1, v, 1)),
                "limit": lambda v: c.begin(limit=v),
                "priority": lambda v: c.begin(priority=v),
                "read_only": lambda v: c.begin(read_only=v),
                "a transaction": lambda v: c.commit(v),
                "a transaction rolled back": lambda v: c.rollback(v),
                "attempts": lambda v: c.transact(lambda _: None, attempts=v),
                "the last number": lambda v: adtb.Numbers(v),
            }
            ran = 0
            for value in (SPLIT, f"\ud800{WORD}", -int(DIGITS) - 0.5, [WORD], {WORD: WORD}):
                for what, run in given.items():
                    with self.subTest(what, value=ascii(value)):
                        self.assertIsInstance(self.quiet(lambda: run(value)), adtb.EncodeError)
                        ran += 1
                with self.subTest("principal"):
                    self.quiet(lambda: c.begin(principal=value))  # type: ignore[arg-type]
            self.assertEqual(ran, 5 * len(given))
        self.assertEqual(len(fake.asked), 1, "nothing is sent")

    def test_no_error_holds_what_a_connection_was_asked_for_with(self) -> None:
        with TemporaryDirectory(prefix="adtb-py-") as directory:
            word = Path(directory) / WORD
            word.write_text(WORD)
            version = adtb.Version(1, bytes(32))
            good: dict[str, Any] = {"address": adtb.Unix(word), "role": "web", "auth": adtb.Peer()}

            def odd(tls: Any) -> dict[str, Any]:
                return {"address": adtb.Tcp(WORD, 1, tls)}

            def tcp(port: object = 1, **tls: Any) -> dict[str, Any]:
                held = adtb.Tls(**{"ca": word, **tls})
                return {"address": adtb.Tcp("127.0.0.1", port, held)}  # type: ignore[arg-type]

            binding = adtb.Binding("web-1.0", version, WORD)
            blob: Any = WORD.encode()
            cases: dict[str, tuple[str, dict[str, Any]]] = {
                "a socket that does not listen": ("transport", {}),
                "a socket that is not there": ("transport", {"address": adtb.Unix(word / WORD)}),
                "a path too long": ("transport", {"address": adtb.Unix(WORD * 50)}),
                "a path no file has": ("options", {"address": adtb.Unix(f"{WORD}\0{WORD}")}),
                "the address": ("options", {"address": WORD}),
                "no TLS": ("plaintext", odd(None)),
                "the tls": ("options", odd(WORD)),
                "the authorities' file": ("options", tcp(ca=f"{word}{WORD}")),
                "the authorities": ("options", tcp()),
                "the authorities' type": ("options", tcp(ca=[WORD])),
                "max_frame": ("options", {"max_frame": int(DIGITS) * 2}),
                "credit": ("options", {"credit": WORD}),
                "timeout": ("options", {"timeout": DIGITS}),
                "the client id": ("options", {"client_id": WORD}),
                "the edition": ("edition", {"edition": WORD}),
                "the binding": ("options", {"binding": WORD}),
                "the binding's edition": ("edition", {"binding": binding}),
                "the auth": ("options", {"auth": WORD}),
                "the password": ("options", {"auth": adtb.Password(f"{WORD}\ud800")}),
                "the password's type": ("options", {"auth": adtb.Password(blob)}),
            }
            for what, (reason, options) in cases.items():
                with self.subTest(what):
                    error = self.quiet(lambda: adtb.connect(**{**good, **options}))
                    assert isinstance(error, adtb.ConnectError)
                    self.assertEqual(error.reason, reason, str(error))
            self.assertNotIn(WORD, repr(adtb.Password(WORD)))
        texts: list[dict[str, Any]] = [
            {"role": SPLIT},
            {"database": SPLIT},
            {"client_name": SPLIT},
            {"binding": adtb.Binding(SPLIT, version, "2026-10")},
            {"binding": adtb.Binding("web-1.0", adtb.Version(1, WORD.encode()), "2026-10")},
        ]
        with Fake() as fake:
            for options in texts:
                with self.subTest(str(options.keys())):
                    error = self.quiet(lambda: fake.connect(**options))
                    self.assertIsInstance(error, adtb.EncodeError)
        self.assertEqual(fake.asked, [])

    def test_no_error_holds_what_a_descriptor_was_given_as(self) -> None:
        for text in (WORD, f'{{"version":"{WORD}"}}', f'{{"version":2,"{WORD}":"{WORD}"}}'):
            self.assertIsInstance(self.quiet(lambda: adtb.Edition(text)), adtb.DescriptorError)
        types: list[object] = [
            WORD,
            {"kind": WORD},
            {"kind": [WORD]},
            {"kind": "I8", WORD: 1},
            {"kind": "Decimal", "scale": WORD},
            {"kind": "key", "relation": "r", "ctors": [WORD], "value": {"kind": "I8"}},
            {"kind": "record", "name": "", "fields": [{"name": WORD, "type": {"kind": "I8"}}] * 2},
        ]
        for type in types:
            self.assertIsInstance(self.quiet(lambda: type_of_json(type)), adtb.DescriptorError)

    def test_no_error_shows_what_a_server_sent(self) -> None:
        word = WORD.encode()
        refused = frame(Got.ERROR, 0, b"\1\0" + bytes([len(word)]) + word)
        for hello in (refused, frame(Got.READY, 0, ready(WORD)), frame(Got.READY, 0, word)):
            with Fake(hello=hello) as fake:
                error = failure(fake.connect)
            assert isinstance(error, adtb.AdtbError)
            self.assertNotIn(WORD, f"{error}{error!r}{error.__cause__!r}{error.__context__!r}")

    def test_a_refused_value_is_named_by_its_parameter_and_place(self) -> None:
        deep = RecordType("R", (Field("all", SetType(Base.Text)),))
        cases: list[tuple[Type, Any, str]] = [
            (Base.Text, SPLIT, "a text is not in NFC at offset 3"),
            (Base.Text, "ab\ud800c", "a text holds a surrogate at offset 2"),
            (
                deep,
                Record({"all": ["b", SPLIT]}),
                "the field all: the element 1: a text is not in NFC at offset 3",
            ),
        ]
        with Fake() as fake:
            c = fake.connect()
            for type, value, why in cases:
                with self.assertRaises(adtb.EncodeError) as caught:
                    c.text("alter role web password p", [Param("p", type, value)])
                self.assertEqual(str(caught.exception), f"the parameter p: {why}")
            with self.assertRaises(adtb.EncodeError) as caught:
                c.text("t", limit=1, retry=1)  # type: ignore[call-arg, arg-type]
            self.assertIn("the options of this request are txn, deadline,", str(caught.exception))
