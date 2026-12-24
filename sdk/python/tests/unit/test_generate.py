import keyword
import json
import os
import random
import re
import subprocess
import sys
import tempfile
import unittest
from decimal import Decimal
from pathlib import Path
from typing import Any, ClassVar

import adtb
from adtb import Base, Ctor, Field, KeyType, NewtypeType, RecordType, SetType, SumType, Type
from adtb.gen import RefusedError, generate
from adtb.gen.names import BUILTINS
from adtb.wiretype import Argument

from ..described import call, described
from ..imported import imported
from ..values import BOOL, SHADE, VALUES, option

I64, TEXT = Base.I64, Base.Text
SDK = Path(__file__).parents[2]


def record(name: str, args: tuple[Argument, ...] = (), /, **fields: Type) -> RecordType:
    return RecordType(name, tuple(Field(name, type) for name, type in fields.items()), args)


def part(type: SumType, *names: str) -> SumType:
    return SumType(type.name, tuple(c for c in type.ctors if c.name in names))


def tags(type: SumType) -> SumType:
    return SumType(type.name, tuple(Ctor(c.tag, c.name) for c in type.ctors))


def faults(directory: Path) -> dict[str, dict[int, str]]:
    """Returns what `mypy --strict` finds in the files of `directory`, by file and line."""
    files = sorted(path.name for path in directory.glob("*.py"))
    checked = subprocess.run(
        ["mypy", "--strict", "--disallow-any-expr", "--no-error-summary", *files],
        cwd=directory,
        env={**os.environ, "MYPYPATH": str(SDK)},
        capture_output=True,
        text=True,
        timeout=120,
    )
    out: dict[str, dict[int, str]] = {file: {} for file in files}
    for line in checked.stdout.splitlines():
        found = re.fullmatch(r"([^:]+):(\d+): error: (.*)", line)
        # Only generated code is held to no Any at all.
        if found and found[1] in out:
            out[found[1]][int(found[2])] = found[3]
    assert checked.returncode in (0, 1), checked.stdout + checked.stderr
    return out


PET = SumType(
    "shelter::Pet",
    (
        Ctor(1030, "Cat", (Field("lives", I64),)),
        Ctor(1031, "Dog", (Field("chip", option(TEXT)),)),
        Ctor(1032, "Fish"),
    ),
)
EMAIL = NewtypeType("shelter::Email", TEXT)


def key(*ctors: int) -> KeyType:
    return KeyType("shelter::pets", ctors, I64)


SHELTER = described(
    call("cats", SetType(part(PET, "Cat"))),
    call("adopt", key(1031, 1030), "txn", pet=key(1030), by=record("", (), name=TEXT, email=EMAIL)),
    call("kinds", SetType(tags(PET))),
    call("every", SetType(record("", (), pet=PET, kept=BOOL, shade=option(part(SHADE, "Dark"))))),
)

SHELTER_CODE = '''"""The bundle web-1.0, written by the generator of adtb's Python SDK. Do not edit."""

import enum
from dataclasses import dataclass
from typing import NewType

import adtb

BINDING = adtb.Binding(
    bundle="web-1.0",
    pins=adtb.Version(
        7,
        bytes.fromhex("0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a"),
    ),
    edition="2026-10",
)

_wire = adtb.Wire(BINDING)


@dataclass(frozen=True, slots=True)
class PetCat:
    lives: int


@dataclass(frozen=True, slots=True)
class PetDog:
    chip: str | None


@dataclass(frozen=True, slots=True)
class PetFish:
    pass


type Pet = PetCat | PetDog | PetFish
_Pet: adtb.SumHost[Pet] = _wire.sum(
    "shelter::Pet",
    (1030, "Cat", PetCat(lives=_wire.I64.field)),
    (1031, "Dog", PetDog(chip=_wire.option(_wire.Text).field)),
    (1032, "Fish", PetFish()),
)

_PetCat: adtb.Host[PetCat] = _Pet.only(PetCat)


@adtb.Function
def cats() -> adtb.Call[list[PetCat]]:
    return _wire.call("query", 1, _wire.set(_PetCat))


@dataclass(frozen=True, slots=True)
class PetsKey:
    value: int


_PetsKey = _wire.key("shelter::pets", PetsKey(value=_wire.I64.field), 1030, 1031)

Email = NewType("Email", str)
_Email = _wire.newtype("shelter::Email", _wire.Text, Email)


@dataclass(frozen=True, slots=True)
class AdoptByArg:
    name: str
    email: Email


_AdoptByArg = _wire.record("", AdoptByArg(name=_wire.Text.field, email=_Email.field))


@adtb.Function
def adopt(*, pet: PetsKey, by: AdoptByArg) -> adtb.Call[PetsKey]:
    return _wire.call(
        "txn",
        2,
        _PetsKey,
        _PetsKey.only(1030).arg("pet", pet),
        _AdoptByArg.arg("by", by),
    )


class TagPet(enum.Enum):
    Cat = 1030
    Dog = 1031
    Fish = 1032


_TagPet = _wire.choice("shelter::Pet", TagPet)


@adtb.Function
def kinds() -> adtb.Call[list[TagPet]]:
    return _wire.call("query", 3, _wire.set(_TagPet))


class Shade(enum.Enum):
    Dark = 1041


_Shade = _wire.choice("app::Shade", Shade)


@dataclass(frozen=True, slots=True)
class EveryRow:
    pet: Pet
    kept: bool
    shade: Shade | None


_EveryRow = _wire.record(
    "",
    EveryRow(pet=_Pet.field, kept=_wire.bool().field, shade=_wire.option(_Shade).field),
)


@adtb.Function
def every() -> adtb.Call[list[EveryRow]]:
    return _wire.call("query", 4, _wire.set(_EveryRow))
'''

GOOGLE = 'IdentityGoogle(IdentitiesKey(bytes(range(16))), UsersKey(7), "g-123")'
HOSTS = [
    ("int", "-2", '"a"'),
    ("int", "-2", "1.5"),
    ("int", "258", "None"),
    ("int", "-(2**63)", 'b"a"'),
    ("float", "1.5", '"a"'),
    ("float", 'float("nan")', "None"),
    ("float", "-0.1", "1j"),
    ("float", 'float("nan")', '"nan"'),
    ("Decimal", 'Decimal("-0.01")', "-0.01"),
    ("Decimal", "Decimal(2**64)", "2**64"),
    ("Decimal", 'Decimal("-170141183460469231731687303715884105.728")', '"1"'),
    ("str", '"\\u00e9\\ufeff"', 'b"a"'),
    ("bytes", 'b"\\0\\xff"', '"a"'),
    ("bytes", 'b"\\7"', "7"),
    ("bytes", "bytes(range(16))", "UUID(int=1)"),
    ("adtb.Instant", "adtb.Instant(1)", "1"),
    ("adtb.Date", "adtb.Date(-1)", "adtb.Instant(1)"),
    ("adtb.Time", "adtb.Time(2)", "2"),
    ("adtb.DateTime", "adtb.DateTime(3)", "adtb.Time(3)"),
    ("adtb.ZonedDateTime", 'adtb.ZonedDateTime(adtb.DateTime(1), "UTC", 3600)', "adtb.DateTime(1)"),
    ("adtb.Duration", "adtb.Duration(-1)", "-1"),
    ("adtb.Period", "adtb.Period(1, -1)", "adtb.Duration(1)"),
    ("None", "None", "()"),
    ("bool", "True", "1"),
    ("str | None", "None", "1"),
    ("str | None", '"a"', 'adtb.Some("a")'),
    ("adtb.Some[str | None] | None", "adtb.Some(None)", '"a"'),
    ("adtb.Some[N] | None", "None", "1"),
    ("adtb.Some[None] | None", "adtb.Some(None)", "True"),
    ("bool", "True", '"True"'),
    ("str | None", '"a"', "1"),
    ("None", "None", '"a"'),
    ("Shade", "Shade.Dark", '"Dark"'),
    ("Literal[Shade.Dark]", "Shade.Dark", "Shade.Light"),
    ("Identity", GOOGLE, "UsersKey(7)"),
    ("IdentityGoogle", GOOGLE, 'IdentityGoogle(UsersKey(7), UsersKey(7), "g-123")'),
    ("Q36Value", 'Q36GivenArgByGoogle("g-123")', '"g-123"'),
    ("Q37Value", 'Q37GivenArg("ann", ["g-123", "a@example.com"])', 'Q37GivenArg("ann", "g")'),
]
"""
The host type of a result of each type of `VALUES` by the table of the SDK's design, the value there
as a parameter takes it and a value of another type.
"""

ARGUMENTS = [
    (Argument("I64"), "I64", "I64"),
    (Argument("Decimal", scale=2), "Decimal2", "(Decimal 2)"),
    (Argument("record", cases=((0, "", ()),)), "Unit", "()"),
    (
        Argument(
            "record",
            cases=((0, "", (("id", Argument("I64")), ("full_name", Argument("Text")))),),
        ),
        "IdFullName",
        "({ id: I64, full_name: Text })",
    ),
    (
        Argument("sum", cases=((1, "Found", (("id", Argument("I64")),)), (2, "Lost", ()))),
        "FoundLost",
        "(Found { id: I64 } | Lost)",
    ),
    (Argument("set", args=(Argument("Text"),)), "SetText", "(Set Text)"),
    (Argument("key", name="a::old_pets"), "OldPetsKey", "(Key a::old_pets)"),
    (Argument("key", name="a::pets", ctors=("Cat",)), "PetsKeyCat", "(Key a::pets.Cat)"),
    (Argument("tag", args=(Argument("declared", name="a::Pet"),)), "TagPet", "(Tag a::Pet)"),
    (Argument("declared", name="prelude::Bool"), "Bool", "prelude::Bool"),
    (
        Argument("declared", name="a::Pet", ctors=("Cat", "Dog")),
        "PetCatDog",
        "(a::Pet.(Cat | Dog))",
    ),
    (
        Argument(
            "declared",
            name="a::Box",
            args=(Argument("declared", name="prelude::Option", args=(Argument("Text"),)),),
        ),
        "BoxOptionText",
        "(a::Box (prelude::Option Text))",
    ),
]
"""Each type argument, what it adds to the name of a type applied to it, and the type so written."""

WORDS = [
    *keyword.kwlist,
    *keyword.softkwlist,
    *["self", "cls", "client", "args", "kwargs", "print", "object", "property", "id", "name"],
    *["value", "field", "of", "host", "wire", "ordinal", "super", "fields", "result"],
    *["adtb", "bool", "builtins", "bytes", "dataclass", "enum", "float", "int", "list", "str"],
]
"""The keywords of Python, words generated code may use and the names the SDK gives its own."""

USES = [
    ("adopt(c, pet=PetsKey(7), by=BY).value", ""),
    ("c.run(adopt.of(pet=PetsKey(7), by=BY), txn=1, priority=3).value", ""),
    ("adopt(c, pet=7, by=BY).value", 'Argument "pet"'),
    ("adopt(c, pet=PetsKey(7)).value", 'Missing named argument "by"'),
    ("adopt(c, pet=PetsKey(7), by=BY, to=1).value", 'Unexpected keyword argument "to"'),
    ('adopt(c, pet=PetsKey(7), by=AdoptByArg("ann", "a@b")).value', 'Argument 2 to "AdoptByArg"'),
    ("adopt.of(pet=PetsKey(7), by=BY)", "Incompatible return value type"),
    ("c.run(adopt.of(pet=PetsKey(7), by=BY)).end", "Incompatible return value type"),
]
"""Uses of the code of `SHELTER` that return a `PetsKey`, and why `mypy` refuses each it does."""


def paged() -> list[dict[str, object]]:
    """Returns a call for each of `ARGUMENTS`, its result an instance of one parametric type."""
    pages = []
    for i, (arg, _, _) in enumerate(ARGUMENTS):
        held = I64 if i % 2 else TEXT
        pages.append(call(f"q{i}", record("a::Page", (arg, Argument("Text")), held=held)))
    ids = [
        NewtypeType("a::Id", I64, (Argument("declared", name=f"a::{name}"),))
        for name in ("Cat", "Dog")
    ]
    return [*pages, call("adopt", I64, cat=ids[0], dog=ids[1])]


HIDDEN: dict[str, tuple[Type, Any, str]] = {
    "int": (Base.SortKey, b"\7", "01 07"),
    "str": (Base.I8, -2, "fe"),
    "bytes": (BOOL, True, "02"),
    "float": (Base.F64, -0.1, "9a 99 99 99 99 99 b9 bf"),
    "bool": (option(TEXT), "a", "05 01 61"),
    "list": (SetType(TEXT), ["a"], "01 01 61"),
    **{f"held_{i}": held for i, held in enumerate(VALUES)},
}
"""A field named as each builtin type and one of each type, its value and its encoding."""


class Drawn:
    """Draws types of every kind, each declared one the same wherever it is drawn."""

    def __init__(self, seed: int) -> None:
        self._random = random.Random(seed)
        self._declared: list[Type] = []
        self.kinds: set[str] = set()
        for i in range(6):
            args = tuple(Argument(base.name) for base in self._random.sample(list(Base), i % 3))
            fields = [Field(f"field_{j}_of_a_long_name", self.type(1)) for j in range(i % 4)]
            made: list[Type] = [
                RecordType(f"a::Record{i}", tuple(fields), args),
                NewtypeType(f"a::Newtype{i}", self.type(1), args),
                SumType(f"a::Choice{i}", tuple(Ctor(1100 + 10 * i + j, f"C{j}") for j in range(3))),
                SumType(
                    f"a::Sum{i}",
                    tuple(Ctor(1200 + 10 * i + j, f"S{j}", tuple(fields[:j])) for j in range(4)),
                    args,
                ),
            ]
            self._declared += made

    def _part(self, type: Type) -> Type:
        """Returns `type` or, of a sum, some of its constructors or its tags."""
        if not isinstance(type, SumType):
            return type
        how = self._random.choice(["whole", "part", "tags"])
        self.kinds.add(how)
        if how == "whole":
            return type
        size = self._random.randint(1, len(type.ctors))
        ctors = sorted(self._random.sample(type.ctors, size), key=lambda c: c.tag)
        some = SumType(type.name, tuple(ctors), type.args)
        return some if how == "part" else SumType(type.name, tags(some).ctors, type.args)

    def type(self, depth: int = 0) -> Type:
        kind = self._random.choice(["base", "declared", "set", "option", "key", "record", "sum"])
        if depth > 3 or (kind == "declared" and not self._declared):
            kind = "base"
        self.kinds.add(kind)
        match kind:
            case "declared":
                return self._part(self._random.choice(self._declared))
            case "set":
                return SetType(self.type(depth + 1))
            case "option":
                return option(self.type(depth + 1))
            case "key":
                ids = sorted(self._random.sample(range(1030, 1034), self._random.randint(0, 3)))
                return KeyType("a::pets", tuple(ids), I64)
            case "record":
                size = self._random.randint(0, 3)
                return record("", (), **{f"r{i}": self.type(depth + 1) for i in range(size)})
            case "sum":
                fields = (Field("held", self.type(depth + 1)),) * self._random.randint(0, 1)
                return SumType("", (Ctor(1, "One", fields), Ctor(2, "Two")))
        bases: list[Type] = [*Base, BOOL, adtb.DecimalType(3)]
        return self._random.choice(bases)


def bare(type: Type) -> Type:
    """Returns `type` without the arguments of declared types, as a server describes it."""

    def fields(held: tuple[Field, ...]) -> tuple[Field, ...]:
        return tuple(Field(f.name, bare(f.type)) for f in held)

    match type:
        case RecordType(name, held):
            return RecordType(name, fields(held))
        case SumType(name, ctors):
            return SumType(name, tuple(Ctor(c.tag, c.name, fields(c.fields)) for c in ctors))
        case SetType(element):
            return SetType(bare(element))
        case KeyType(relation, ids, value):
            return KeyType(relation, ids, bare(value))
        case NewtypeType(name, inner):
            return NewtypeType(name, bare(inner))
    return type


class GenerateTest(unittest.TestCase):
    directory: ClassVar[Path]
    faults: ClassVar[dict[str, dict[int, str]]]
    """What one run of `mypy`, which takes over a second to start, finds in every file here."""
    drawn: ClassVar[list[tuple[str, list[Type], set[str]]]]
    """The name of each module of drawn types, the types and the kinds of them."""
    words: ClassVar[dict[str, dict[str, str]]]
    """Why each word of `WORDS` is refused as the name of a call, a parameter and a field."""

    @classmethod
    def setUpClass(cls) -> None:
        held = tempfile.TemporaryDirectory(prefix="adtb-py-")
        cls.addClassCleanup(held.cleanup)
        cls.directory = Path(held.name)
        calls = [call(f"q{i}", type, given=type) for i, (type, _, _) in enumerate(VALUES)]
        cls.write("values", generate(described(*calls)))
        head = "from decimal import Decimal; from typing import Literal, assert_type; "
        head += "from uuid import UUID; import adtb; from values import *"
        for at, name in [(1, "right"), (2, "wrong")]:
            lines = [
                f"assert_type(q{i}(C, given={host[at]}).value, {host[0]})"
                for i, host in enumerate(HOSTS)
            ]
            cls.write(name, "\n".join([f"{head}; C: adtb.Client", *lines]))
        cls.write("shelter", generate(SHELTER))
        cls.write("pages", generate(described(*paged())))
        head = 'import adtb; from shelter import *; BY = AdoptByArg("ann", Email("a@b"))'
        lines = [
            f"def u{i}(c: adtb.Client) -> PetsKey: return {use}" for i, (use, _) in enumerate(USES)
        ]
        cls.write("uses", "\n".join([head, *lines]))
        cls.write(
            "ids", "import adtb; from pages import *\ndef use(c: adtb.Client) -> None: "
            "adopt(c, cat=IdCat(1), dog=IdDog(2))\ndef wrong(c: adtb.Client) -> None: "
            "adopt(c, cat=IdDog(1), dog=IdDog(2))",
        )
        cls.words = {}
        taken = []
        for word in WORDS:
            stated = {
                "call": call(word, TEXT),
                "parameter": call(f"p_{word.lower()}", TEXT, **{word: TEXT}),
                "field": call(f"f_{word.lower()}", record("", (), **{word: TEXT}, last=TEXT)),
            }
            why = cls.words[word] = {}
            for what, each in stated.items():
                try:
                    generate(described(each))
                    taken.append(each)
                except RefusedError as e:
                    why[what] = str(e)
        cls.write("words", generate(described(*taken)))
        cls.write("empty", generate(described()))
        some = [call("two", SetType(part(PET, "Cat", "Fish"))), call("fish", part(PET, "Fish"))]
        some += [call("tag", part(tags(PET), "Cat", "Dog")), call("cat", part(tags(PET), "Cat"))]
        fields = tuple(Field(name, type) for name, (type, _, _) in HIDDEN.items())
        ctors = Ctor(1026, "Full", fields), Ctor(1027, "Empty")
        cls.write(
            "hidden",
            generate(
                described(
                    call("whole", RecordType("", fields), given=RecordType("a::Whole", fields)),
                    call("some", SumType("a::Some", ctors), given=SumType("a::Some", ctors)),
                )
            ),
        )
        cls.write("parts", generate(described(*some)))
        checks = {"two": "list[PetCat | PetFish]", "fish": "PetFish", "tag": "TagPet"}
        checks["cat"] = "Literal[TagPet.Cat]"
        head = "import adtb; from typing import Literal, assert_type; from parts import *"
        head += "; C: adtb.Client"
        lines = [f"assert_type({name}(C).value, {host})" for name, host in checks.items()]
        cls.write("asks", "\n".join([head, *lines]))
        cls.drawn = []
        for seed in range(12):
            draws = Drawn(seed)
            types = [draws.type() for _ in range(20)]
            cls.drawn.append((f"drawn_{seed}", types, draws.kinds))
            calls = [call(f"q{i}", type, given=type) for i, type in enumerate(types)]
            cls.write(f"drawn_{seed}", generate(described(*calls)))
        cls.faults = faults(cls.directory)

    @classmethod
    def write(cls, name: str, code: str) -> None:
        (cls.directory / f"{name}.py").write_text(code, encoding="utf-8")

    def test_generated_code_reads_as_a_person_would_write_it_the_same_each_time(self) -> None:
        self.maxDiff = None
        self.assertEqual(generate(SHELTER), SHELTER_CODE)
        self.assertEqual(generate(SHELTER), SHELTER_CODE)
        self.assertEqual(self.faults["shelter.py"], {})

    def test_each_type_has_the_host_type_of_the_table_and_reads_and_writes_as_specified(
        self,
    ) -> None:
        module = imported(self.directory / "values.py")
        names = {**vars(module), "Decimal": Decimal}
        self.assertEqual(len(HOSTS), len(VALUES))
        for i, ((_, _, data), (_, value, _)) in enumerate(zip(VALUES, HOSTS, strict=True)):
            with self.subTest(i, value=value):
                made = getattr(module, f"q{i}").of(given=eval(value, names))
                self.assertEqual(made.encoded(), bytes.fromhex(data))
                (given,) = made.args
                # A NaN is not equal to itself.
                self.assertEqual(repr(given.host.decode(bytes.fromhex(data))), repr(given.value))
                result = made.result.decode(bytes.fromhex(data))
                self.assertEqual(made.result.encode(result), bytes.fromhex(data))
        self.assertEqual((self.faults["values.py"], self.faults["right.py"]), ({}, {}))

    def test_a_place_that_takes_some_constructors_of_a_sum_takes_a_part_of_its_type(self) -> None:
        module = imported(self.directory / "parts.py")
        # The tags are 1030 to 1032. A sum of one constructor writes none.
        for name, data, value in [
            ("two", "02 8608 0100000000000000 8808", [module.PetCat(1), module.PetFish()]),
            ("fish", "", module.PetFish()),
            ("tag", "8708", module.TagPet.Dog),
            ("cat", "", module.TagPet.Cat),
        ]:
            with self.subTest(name):
                host = getattr(module, name).of().result
                self.assertEqual(host.decode(bytes.fromhex(data)), value)
                self.assertEqual(host.encode(value), bytes.fromhex(data))
        self.assertEqual((self.faults["parts.py"], self.faults["asks.py"]), ({}, {}))

    def test_the_hosts_of_any_types_are_of_those_types_and_pass_the_checker(self) -> None:
        for name, types, kinds in self.drawn:
            module = imported(self.directory / f"{name}.py")
            for i, type in enumerate(types):
                with self.subTest(name, i=i):
                    made = getattr(module, f"q{i}").of(given=None)
                    hosts = [made.result.type, made.args[0].host.type]
                    self.assertEqual(hosts, [bare(type)] * 2)
            self.assertEqual(self.faults[f"{name}.py"], {}, name)
            every = {"base", "declared", "set", "option", "key", "record", "sum"}
            self.assertLessEqual(every, kinds, name)
        parts = [part for _, _, kinds in self.drawn for part in kinds & {"whole", "part", "tags"}]
        self.assertGreaterEqual(min(parts.count(p) for p in ("whole", "part", "tags")), 6)

    def test_an_argument_of_another_type_is_an_error_of_the_checker_for_each_type(self) -> None:
        found = self.faults["wrong.py"]
        for i, (host, _, wrong) in enumerate(HOSTS):
            with self.subTest(host, wrong=wrong):
                self.assertIn("[arg-type]", found.get(i + 2, "nothing"))

    def test_a_call_is_checked_as_a_function_of_its_parameters_by_name(self) -> None:
        found = self.faults["uses.py"]
        for i, (use, why) in enumerate(USES):
            with self.subTest(use):
                self.assertTrue(found.get(i + 2, "").startswith(why), found.get(i + 2))
                self.assertEqual(i + 2 in found, why != "")
        self.assertEqual(list(self.faults["ids.py"]), [3])

    def test_an_instance_of_a_parametric_type_takes_its_arguments_names_in_order(self) -> None:
        code = (self.directory / "pages.py").read_text(encoding="utf-8")
        for i, (arg, name, written) in enumerate(ARGUMENTS):
            with self.subTest(written):
                held = "int" if i % 2 else "str"
                self.assertIn(f"class Page{name}Text:\n    held: {held}\n", code)
                self.assertIn(f"def q{i}() -> adtb.Call[Page{name}Text]:", code)
                boxes = record("", (), one=record("a::Box", (arg,)), other=record(f"b::Box{name}"))
                with self.assertRaises(RefusedError) as caught:
                    generate(described(call("q", boxes)))
                both = f'the type "a::Box {written}" and the type "b::Box{name}"'
                self.assertEqual(str(caught.exception), f"{both} both take the name Box{name}")
        self.assertEqual(self.faults["pages.py"], {})

    def test_each_word_is_a_name_the_code_works_under_or_is_refused_by_name(self) -> None:
        module = imported(self.directory / "words.py")
        self.assertEqual(self.faults["words.py"], {})
        for word, why in self.words.items():
            if word[0].isupper() or word == "_":
                self.assertEqual(set(why), {"call", "parameter", "field"})
                continue
            reserves = f"takes the name {word}, which Python reserves"
            uses = f"takes the name {word}, which generated code uses"
            if word in BUILTINS:
                self.assertEqual(set(why), {"call"})
            with self.subTest(word):
                if keyword.iskeyword(word):
                    self.assertEqual(set(why), {"call", "parameter", "field"})
                    self.assertTrue(all(reserves in each for each in why.values()), why)
                else:
                    self.assertTrue(all(uses in each for each in why.values()), why)
                if "parameter" not in why:
                    made = getattr(module, f"p_{word}").of(**{word: "a"})
                    self.assertEqual(made.encoded(), b"\1a")
        used = {word for word, why in self.words.items() if any("uses" in w for w in why.values())}
        self.assertLessEqual({"adtb", "builtins", "bytes", "enum", "int", "list", "str"}, used)

    def test_a_class_with_a_field_named_as_a_builtin_type_holds_fields_of_every_type(self) -> None:
        module = imported(self.directory / "hidden.py")
        self.assertEqual(self.faults["hidden.py"], {})
        data = b"".join(bytes.fromhex(data) for _, _, data in HIDDEN.values())
        for name, head in [("whole", ""), ("some", "8208")]:
            with self.subTest(name):
                made = getattr(module, name).of(given=None)
                value = made.result.decode(bytes.fromhex(head) + data)
                self.assertEqual(made.result.encode(value), bytes.fromhex(head) + data)
                self.assertEqual(value.list, ["a"])
                self.assertEqual((value.bytes, value.int, value.str), (True, b"\7", -2))
        self.assertLessEqual(BUILTINS, HIDDEN.keys())

    def test_a_descriptor_without_code_is_refused_by_what_it_holds(self) -> None:
        def one(type: Type, name: str = "q") -> dict[str, object]:
            return call(name, type)

        def held(type: Type) -> SumType:
            return SumType("a::S", (Ctor(1040, "A", (Field("a", type),)),))

        sets: Type = TEXT
        for _ in range(250):
            sets = SetType(sets)
        retagged = SumType("a::S", (Ctor(1040, "B", (Field("a", TEXT),)),))
        two = '"a::S" names two types'
        nones = SumType("a::Maybe", (Ctor(1040, "None"), Ctor(1041, "Any")))
        taken = "takes the name"
        refused = [
            (
                described(one(TEXT), one(I64)),
                'the query "q" and the query "q" both take the name q',
            ),
            (
                described(one(record("", (), a=record("a::T"), b=record("b::T")))),
                'the type "a::T" and the type "b::T" both take the name T',
            ),
            (
                described(one(record("", (), pet=PET, other=record("a::PetCat")))),
                'the constructor Cat of Pet and the type "a::PetCat" both take the name PetCat',
            ),
            (
                described(one(record("", (), a=TEXT)), one(record("a::QValue"), "r")),
                'an anonymous record and the type "a::QValue" both take the name QValue',
            ),
            (described(one(record("a::S", (), x=TEXT)), one(record("a::S", (), x=I64), "r")), two),
            (described(one(held(TEXT)), one(held(I64), "r")), two),
            (described(one(held(TEXT)), one(retagged, "r")), two),
            (described(one(held(TEXT)), one(record("a::S"), "r")), two),
            (described(one(record("a::S")), one(held(TEXT), "r")), two),
            (
                described(one(KeyType("a::r", (1,), I64)), one(KeyType("a::r", (1,), TEXT), "r")),
                'the key of "a::r" names two types',
            ),
            (
                described(one(record("a::Decimal"))),
                f'the type "a::Decimal" {taken} Decimal, which generated code uses',
            ),
            (described(one(nones)), f"a constructor of Maybe {taken} None, which Python reserves"),
            (
                described(one(TEXT, "a;b")),
                'the query "a;b" has the name "a;b", which the schema language does not allow',
            ),
            (described(one(record("T"))), 'the type "T" is not named MODULE::NAME'),
            (described(one(sets)), "the item q nests deeper than Python reads"),
            (
                described(one(TEXT), edition="2099-01"),
                'this SDK does not implement the edition "2099-01"',
            ),
            (
                described(one(TEXT), version=2),
                "a descriptor's version is none of (3,), or it is no JSON",
            ),
            (
                described(one(SumType("prelude::Bool", (Ctor(2, 'T"'),)))),
                r'the name "T\"" is no name of a descriptor',
            ),
            *(
                (
                    described().replace('"web-1.0"', json.dumps(name)),
                    f"the bundle's name {json.dumps(name)} is no FAMILY-VERSION",
                )
                for name in ['web-1.0"""\nimport os', "web", "web-", "Web-1", "1-1", "web-1.x", ""]
            ),
            (
                described().replace('"True": "2"', '"True": "3"'),
                "the ids of Bool or Option are not those of 2026-10",
            ),
        ]
        for text, why in refused:
            with self.subTest(why):
                with self.assertRaises((RefusedError, adtb.DescriptorError)) as caught:
                    generate(text)
                self.assertEqual(str(caught.exception), why)

    def test_the_command_writes_the_code_or_exits_with_2_and_writes_nothing(self) -> None:
        with tempfile.TemporaryDirectory(prefix="adtb-py-") as directory:
            stated, out = Path(directory, "d.json"), Path(directory, "out.py")

            def ran(*args: str) -> tuple[int, str, str, bool]:
                done = subprocess.run(
                    [sys.executable, "-m", "adtb.gen", str(stated), *args],
                    cwd=SDK,
                    capture_output=True,
                    text=True,
                    timeout=60,
                )
                return done.returncode, done.stdout, done.stderr, out.exists()

            stated.write_text(described(call("class", TEXT)))
            why = 'adtb: the query "class" takes the name class, which Python reserves\n'
            self.assertEqual(ran("--out", str(out)), (2, "", why, False))
            self.assertEqual(ran(), (2, "", why, False))
            stated.write_text(SHELTER)
            self.assertEqual(ran(), (0, SHELTER_CODE, "", False))
            self.assertEqual(ran("--out", str(out)), (0, "", "", True))
            self.assertEqual(out.read_text(), SHELTER_CODE)

    def test_the_code_of_a_bundle_of_no_call_holds_its_binding_alone(self) -> None:
        module = imported(self.directory / "empty.py")
        pins = adtb.Version(7, bytes([10]) * 32)
        self.assertEqual(module.BINDING, adtb.Binding("web-1.0", pins, "2026-10"))
        self.assertEqual({name for name in vars(module) if name[0] != "_"}, {"BINDING", "adtb"})
        self.assertEqual(self.faults["empty.py"], {})

    def test_a_type_of_256_levels_reads_and_writes_under_the_interpreters_own_limit(self) -> None:
        type: Type = I64
        for _ in range(255):
            type = record("", (), a=type)
        with tempfile.TemporaryDirectory(prefix="adtb-py-") as directory:
            path = Path(directory, "deep.py")
            path.write_text(generate(described(call("q", type))))
            host = imported(path)._QValue
            data = (7).to_bytes(8, "little")
            self.assertEqual(host.encode(host.decode(data)), data)
