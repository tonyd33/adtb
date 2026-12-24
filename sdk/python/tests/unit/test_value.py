import json
import math
import sys
import unittest
from collections.abc import Callable
from decimal import Decimal

import adtb
from adtb import Base, Ctor, Field, Key, Record, RecordType, SetType, Some, SumType, Type, Value
from adtb.wire import Reader, whole, written
from adtb.wiretype import Argument, read_type, type_of_json, write_type

from ..values import BOOL, G_123, GOOGLE, IDENTITY, SHADE, UNIT, UUID, VALUES, dark, option

CODEC = adtb.EDITIONS[-1].codec
TEXTS = SetType(Base.Text)


def encoded(type: Type, value: Value) -> str:
    write = CODEC.writer(type)
    return written(lambda w: write(w, value)).hex()


def decoded(type: Type, data: str) -> Value:
    return whole(bytes.fromhex(data), CODEC.reader(type))


def spaceless(text: str) -> str:
    return bytes.fromhex(text).hex()


DESCRIPTORS: list[tuple[str, Type]] = [
    ("01", Base.I8),
    ("02", Base.I16),
    ("03", Base.I32),
    ("04", Base.I64),
    ("05", Base.F32),
    ("06", Base.F64),
    ("07 02", adtb.DecimalType(2)),
    ("08", Base.Text),
    ("09", Base.Bytes),
    ("0a", Base.Instant),
    ("0b", Base.Date),
    ("0c", Base.Time),
    ("0d", Base.DateTime),
    ("0e", Base.ZonedDateTime),
    ("0f", Base.Duration),
    ("10", Base.Period),
    ("11", Base.SortKey),
    ("12", Base.Uuid),
    ("20 00 00", UNIT),
    ("20 01 52 01 01 61 08", RecordType("R", (Field("a", Base.Text),))),
    (
        "21 00 02 01 01 41 00 02 01 42 01 01 62 04",
        SumType("", (Ctor(1, "A"), Ctor(2, "B", (Field("b", Base.I64),)))),
    ),
    ("22 08", TEXTS),
    ("23 01 72 01 92 08 12", adtb.KeyType("r", (1042,), Base.Uuid)),
    ("24 01 4e 08", adtb.NewtypeType("N", Base.Text)),
]
"""Descriptors and what they describe, written out from the specification's table."""

NESTS: dict[str, tuple[Callable[[Type], Type], Callable[[Value], Value]]] = {
    "record": (lambda t: RecordType("R", (Field("a", t),)), lambda v: Record({"a": v})),
    "sum": (
        lambda t: SumType("S", (Ctor(1024, "A", (Field("a", t),)), Ctor(1025, "B"))),
        lambda v: Record({"a": v}, "A"),
    ),
    "option": (option, Some),
    "set": (SetType, lambda v: [v]),
    "key": (lambda t: adtb.KeyType("r", (), t), lambda v: Key("r", v)),
    "newtype": (lambda t: adtb.NewtypeType("N", t), lambda v: v),
}
"""How each type that holds another does, and how a value of it holds one of the other."""


def json_of(type: Type) -> object:
    """Returns the JSON form of a type `NESTS` makes."""
    match type:
        case Base():
            return {"kind": type.name}
        case RecordType(name, fields):
            held = [{"name": f.name, "type": json_of(f.type)} for f in fields]
            return {"kind": "record", "name": name, "args": [], "fields": held}
        case SumType(name, ctors):
            made = []
            for c in ctors:
                held = [{"name": f.name, "type": json_of(f.type)} for f in c.fields]
                made.append({"tag": str(c.tag), "name": c.name, "fields": held})
            return {"kind": "sum", "name": name, "args": [], "ctors": made}
        case SetType(element):
            return {"kind": "set", "element": json_of(element)}
        case adtb.KeyType(relation, ids, value):
            tags = [str(i) for i in ids]
            return {"kind": "key", "relation": relation, "ctors": tags, "value": json_of(value)}
        case adtb.NewtypeType(name, inner):
            return {"kind": "newtype", "name": name, "args": [], "inner": json_of(inner)}
        case adtb.DecimalType(scale):
            return {"kind": "Decimal", "scale": scale}


class ValueTest(unittest.TestCase):
    def test_each_value_reads_and_writes_as_the_specification_lays_it_out(self) -> None:
        for type, value, data in VALUES:
            with self.subTest(type):
                self.assertEqual(encoded(type, value), spaceless(data))
                got = decoded(type, data)
                if isinstance(value, float) and math.isnan(value):
                    self.assertTrue(isinstance(got, float) and math.isnan(got))
                else:
                    self.assertEqual(got, value)
                    self.assertEqual(str(got), str(value))

    def test_a_set_is_written_in_ascending_order_of_its_encodings(self) -> None:
        self.assertEqual(encoded(TEXTS, ["b", "aa", "a"]), spaceless("03 01 61 01 62 02 61 61"))

    def test_a_decimal_of_fewer_or_only_zero_digits_more_is_the_same_number(self) -> None:
        cent = adtb.DecimalType(2)
        for given in ("1.5", "1.50", "1.5000", "15E-1", "1.5" + "0" * 5000):
            self.assertEqual(encoded(cent, Decimal(given)), spaceless("96" + "00" * 15), given)
        self.assertEqual(str(decoded(cent, "96" + "00" * 15)), "1.50")

    def test_an_int_a_float_holds_is_one(self) -> None:
        self.assertEqual(encoded(Base.F64, 1), encoded(Base.F64, 1.0))

    def test_bytes_that_are_no_canonical_value_of_their_type_are_malformed(self) -> None:
        cases: list[tuple[str, Type, str]] = [
            ("a value cut short", Base.I64, "00 00 00 00 00 00 00"),
            ("bytes left over", Base.I8, "00 00"),
            ("-0 as an F32", Base.F32, "00 00 00 80"),
            ("-0 as an F64", Base.F64, "00 00 00 00 00 00 00 80"),
            ("a NaN with another payload", Base.F32, "01 00 c0 7f"),
            ("a NaN with its sign set", Base.F64, "00 00 00 00 00 00 f8 ff"),
            ("text not in NFC", Base.Text, "03 65 cc 81"),
            ("text not in UTF-8", Base.Text, "01 ff"),
            ("a surrogate", Base.Text, "03 ed a0 80"),
            ("a length not in its shortest form", Base.Text, "81 00 61"),
            ("a length past the bytes", Base.Text, "02 61"),
            ("a length of 11 bytes", Base.Text, "80" * 10 + "00"),
            ("a length past 64 bits", Base.Text, "ff" * 9 + "02"),
            ("a tag the sum lacks", IDENTITY, f"90 08 {UUID.hex()} 07 {'00' * 7} {G_123}"),
            ("a tag Bool lacks", BOOL, "03"),
            ("a tag Option lacks", option(Base.Text), "06"),
            ("a tag a sum without fields lacks", SHADE, "92 08"),
            ("a set out of order", TEXTS, "02 01 62 01 61"),
            ("a set holding an element twice", TEXTS, "02 01 61 01 61"),
            ("a set counting more elements than bytes", TEXTS, "ff" * 9 + "01 01 61"),
            ("two elements of no bytes", SetType(UNIT), "02"),
        ]
        for what, type, data in cases:
            with self.subTest(what), self.assertRaises(adtb.MalformedError):
                decoded(type, data)

    def test_a_host_value_that_is_none_of_its_type_is_refused(self) -> None:
        one = RecordType("", (Field("a", Base.I64),))
        cases: list[tuple[str, Type, object]] = [
            ("an I8 out of range", Base.I8, 128),
            ("a bool as an I8", Base.I8, True),
            ("a float as an I32", Base.I32, 1.0),
            ("an I64 out of range", Base.I64, 2**63),
            ("a double no F32 holds", Base.F32, 0.1),
            ("a double past every F32", Base.F32, 1e300),
            ("an int no F64 holds", Base.F64, 2**53 + 1),
            ("an int past every F64", Base.F64, 10**400),
            ("-0.0", Base.F64, -0.0),
            ("a decimal of more digits", adtb.DecimalType(2), Decimal("0.001")),
            ("a decimal past 128 bits", adtb.DecimalType(0), Decimal(2**127)),
            ("a decimal of a huge exponent", adtb.DecimalType(0), Decimal("1E+999999999999")),
            ("a decimal that is no number", adtb.DecimalType(0), Decimal("NaN")),
            ("an infinite decimal", adtb.DecimalType(0), Decimal("Infinity")),
            ("a float as a decimal", adtb.DecimalType(0), 1.0),
            ("text not in NFC", Base.Text, "é"),
            ("a surrogate", Base.Text, "\ud800"),
            ("a uuid of 15 bytes", Base.Uuid, bytes(15)),
            ("a bytearray", Base.Bytes, bytearray(1)),
            ("a time as an instant", Base.Instant, adtb.Time(1)),
            ("a field missing", one, Record({})),
            ("a field too many", one, Record({"a": 1, "b": 1})),
            ("a mapping as a record", one, {"a": 1}),
            ("a constructor as a record", one, Record({"a": 1}, "A")),
            ("a constructor the sum lacks", IDENTITY, Record(GOOGLE.fields, "Apple")),
            ("a key of another relation", adtb.KeyType("r", (), Base.I8), Key("s", 7)),
            ("a choice the sum lacks", SHADE, Base.I8),
            ("a constructor's name", SHADE, "Dark"),
            ("an int as a Bool", BOOL, 1),
            ("false as True alone", SumType(BOOL.name, BOOL.ctors[1:]), False),
            ("an inner option with no Some", option(option(Base.Text)), "a"),
            ("an element twice", TEXTS, ["a", "a"]),
            ("a str as a set", TEXTS, "ab"),
        ]
        for what, type, value in cases:
            with self.subTest(what), self.assertRaises(adtb.EncodeError):
                encoded(type, value)  # type: ignore[arg-type]

    def test_choices_of_two_results_are_equal_when_their_sum_and_constructor_are(self) -> None:
        self.assertEqual(decoded(SHADE, "91 08"), dark())
        self.assertEqual(hash(decoded(SHADE, "91 08")), hash(dark()))
        self.assertNotEqual(decoded(SHADE, "90 08"), dark())
        self.assertNotEqual(decoded(SumType("app::Tone", SHADE.ctors), "91 08"), dark())

    def test_a_sum_whose_names_the_language_does_not_allow_is_malformed(self) -> None:
        for name in ("mro", "__init__", "_generate_next_value_", "_x_", "a", "", "A b", "A\0"):
            with self.subTest(name), self.assertRaises(adtb.MalformedError):
                CODEC.reader(SumType("S", (Ctor(1040, name), Ctor(1041, "B"))))

    def test_each_descriptor_reads_and_writes_as_the_specifications_table_states(self) -> None:
        for data, type in DESCRIPTORS:
            with self.subTest(data):
                self.assertEqual(whole(bytes.fromhex(data), read_type), type)
                self.assertEqual(written(lambda w: write_type(w, type)).hex(), spaceless(data))
                self.assertEqual(type_of_json(json_of(type)), type)

    def test_a_descriptor_the_table_lacks_is_malformed(self) -> None:
        cases = [
            "00",
            "13",
            "25",
            "07 80 02",
            "21 00 00",
            "21 00 02 01 01 41 00 01 01 42 00",
            "21 00 02 01 01 41 00 02 01 41 00",
            "20 00 02 01 61 08 01 61 08",
            "20 00 ff ff ff ff 0f",
        ]
        for data in cases:
            with self.subTest(data), self.assertRaises(adtb.MalformedError):
                whole(bytes.fromhex(data), read_type)

    def test_a_type_reads_with_each_argument_a_descriptor_states_and_no_other(self) -> None:
        text: dict[str, object] = {"kind": "Text"}
        field = {"name": "a", "type": text}
        ctor = {"tag": "1", "name": "A", "fields": [field]}
        of_text = Argument("Text")
        fields = (("a", of_text),)
        stated: list[tuple[dict[str, object], Argument]] = [
            (text, of_text),
            ({"kind": "Decimal", "scale": 2}, Argument("Decimal", scale=2)),
            ({"kind": "record", "fields": [field]}, Argument("record", cases=((0, "", fields),))),
            ({"kind": "sum", "ctors": [ctor]}, Argument("sum", cases=((1, "A", fields),))),
            ({"kind": "set", "element": text}, Argument("set", args=(of_text,))),
            (
                {"kind": "key", "relation": "a::r", "ctors": ["A"]},
                Argument("key", name="a::r", ctors=("A",)),
            ),
            ({"kind": "tag", "of": text}, Argument("tag", args=(of_text,))),
            (
                {"kind": "declared", "name": "a::T", "args": [text], "ctors": None},
                Argument("declared", name="a::T", args=(of_text,)),
            ),
        ]
        refused: list[object] = [None, "Text", {"kind": "Interval"}]
        refused.append({"kind": "Decimal", "scale": 256})
        for argument, _ in stated:
            refused += [{**argument, "added": 0}, *({**argument, k: True} for k in argument)]
        refused.append({"kind": "record", "fields": [{"name": "a", "type": {"kind": "Interval"}}]})
        deep: object = text
        for _ in range(255):
            deep = {"kind": "set", "element": deep}

        def newtype(argument: object) -> object:
            return {"kind": "newtype", "name": "a::N", "args": [argument], "inner": text}

        for argument, read in stated:
            with self.subTest(argument):
                want = adtb.NewtypeType("a::N", Base.Text, (read,))
                self.assertEqual(type_of_json(newtype(argument)), want)
        self.assertGreater(len(refused), 25)
        for wrong in [*refused, deep]:
            with self.subTest(wrong), self.assertRaises(adtb.DescriptorError):
                type_of_json(newtype(wrong))

    def test_a_type_of_256_levels_works_under_the_interpreters_own_limit(self) -> None:
        self.assertEqual(sys.getrecursionlimit(), 1000)
        for name, (hold, held) in NESTS.items():
            with self.subTest(name):
                type: Type = Base.I8
                value: Value = 5
                form: object = {"kind": "I8"}
                for level in range(255):
                    type = hold(type)
                    # The innermost Option holds a type `None` is no value of, and so holds no Some.
                    value = value if name == "option" and level == 0 else held(value)
                form = json_of(type)
                data = written(lambda w: write_type(w, type))
                self.assertEqual(written(lambda w: write_type(w, whole(data, read_type))), data)
                read = type_of_json(json.loads(json.dumps(form)))
                self.assertEqual(written(lambda w: write_type(w, read)), data)
                bytes_of = encoded(type, value)
                self.assertEqual(encoded(type, decoded(type, bytes_of)), bytes_of)
                deeper = hold(type)
                with self.assertRaises(adtb.EncodeError):
                    written(lambda w: write_type(w, deeper))
                with self.assertRaises(adtb.DescriptorError):
                    type_of_json({"kind": "set", "element": form})
                with self.assertRaises(adtb.MalformedError):
                    whole(b"\x22" + data, read_type)

    def test_a_reader_never_reads_past_a_count_it_has_no_bytes_for(self) -> None:
        for data in ("ff" * 9 + "01", "80 80 80 80 01", "03 00"):
            with self.subTest(data), self.assertRaises(adtb.MalformedError):
                Reader(bytes.fromhex(data)).count()
