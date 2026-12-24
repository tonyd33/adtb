import ast
import sys
from collections.abc import Callable, Iterable, Sequence
from dataclasses import dataclass, field

from ..edition import edition
from ..messages import Binding
from ..value import Codec
from ..wire import Version
from ..wiretype import (
    Argument,
    Base,
    Ctor,
    DecimalType,
    Field,
    KeyType,
    NewtypeType,
    RecordType,
    SetType,
    SumType,
    Type,
)
from .descriptor import BundleCall, read_bundle
from .layout import WIDTH, Doc, Group, flat, laid
from .names import (
    BUILTINS,
    USED,
    Names,
    RefusedError,
    applied,
    camel,
    local,
    names_of,
    spelled,
    written,
)

_HEADER = '"""The bundle {}, written by the generator of adtb\'s Python SDK. Do not edit."""\n'

_FRAMES = 20_000
"""The interpreter's limit while it generates: a type takes several frames for each level."""

_BASE = {
    Base.I8: "int",
    Base.I16: "int",
    Base.I32: "int",
    Base.I64: "int",
    Base.F32: "float",
    Base.F64: "float",
    Base.Text: "str",
    Base.Bytes: "bytes",
    Base.SortKey: "bytes",
    Base.Uuid: "bytes",
    Base.Instant: "adtb.Instant",
    Base.Date: "adtb.Date",
    Base.Time: "adtb.Time",
    Base.DateTime: "adtb.DateTime",
    Base.ZonedDateTime: "adtb.ZonedDateTime",
    Base.Duration: "adtb.Duration",
    Base.Period: "adtb.Period",
}
"""The host type of each base type, as generated code spells it."""

type _Named = tuple[str, tuple[Argument, ...]]
"""A declared type: its name and the arguments it is applied to."""


@dataclass(frozen=True, slots=True)
class _Coded:
    """The code of a type: its host type and its host."""

    type: Doc
    host: Doc
    plain: bool = True
    """Whether the host type is a class, which alone a NewType wraps."""


@dataclass(slots=True)
class _Declared:
    """What the calls reach of one declared type at its arguments."""

    one: Type | None = None
    """The type, of a record or a newtype."""
    ctors: dict[str, Ctor] = field(default_factory=dict)
    """Each constructor reached of a sum of which one has fields."""
    choices: list[tuple[Ctor, ...]] = field(default_factory=list)
    """The constructors of each place that lists none with fields."""

    def tags(self) -> list[Ctor]:
        """Returns each constructor of the places that hold tags alone."""
        return _by_tag({c for held in self.choices if not self.holds(held) for c in held})

    def holds(self, choice: tuple[Ctor, ...]) -> bool:
        """Returns whether a place that lists `choice` holds values of the sum itself."""
        return bool(self.ctors) and all(self.ctors.get(c.name, c) == c for c in choice)


def _by_tag(ctors: Iterable[Ctor]) -> list[Ctor]:
    return sorted(ctors, key=lambda c: c.tag)


def _quoted(name: str) -> str:
    return f'"{written(name)}"'


def _call(to: str, *args: Doc) -> Doc:
    return Group(f"{to}(", args, ")")


def _dataclass(name: str, fields: Sequence[Doc]) -> str:
    held = "".join(f"    {laid(line, 4)}\n" for line in fields) or "    pass\n"
    return f"@dataclass(frozen=True, slots=True)\nclass {name}:\n{held}"


def _qualified(type: Doc) -> Doc:
    """Returns the host type `type` with each builtin type named by its module."""
    match type:
        case str():
            return f"builtins.{type}" if type in BUILTINS else type
        case Group(open, items, close, between):
            of = f"builtins.{open}" if open.removesuffix("[") in BUILTINS else open
            return Group(of, [_qualified(item) for item in items], close, between)
        case _:
            return [_qualified(part) for part in type]


class _Module:
    """The items of one generated module, each after those it names."""

    def __init__(self, codec: Codec, calls: Sequence[BundleCall]) -> None:
        self.items: list[str] = []
        self.uses: set[tuple[str, str]] = set()
        """What the items import of the standard library: a module, and a name of it or none."""
        self._codec = codec
        self._names = Names()
        self._hosts: set[str] = set()
        self._declared: dict[_Named, _Declared] = {}
        self._keys: dict[str, KeyType] = {}
        """The key of each relation, naming every constructor a key of it reached names."""
        self._written: dict[object, _Coded] = {}
        """The code of each item that has a name of its own, by what it is of."""
        for call in calls:
            for type in [*(p.type for p in call.params), call.result]:
                self._reach(type)
        for known in self._declared.values():
            for held in filter(known.holds, known.choices):
                known.ctors.update({c.name: c for c in held})

    def _reach(self, type: Type) -> None:
        """Record what `type` names, refusing two types of one name and the same arguments."""
        match type:
            case SetType(element):
                self._reach(element)
            case KeyType(relation, ctors, value):
                known = self._keys.get(relation, type)
                if known.value != value:
                    raise RefusedError(f'the key of "{relation}" names two types')
                every = tuple(sorted({*known.ctors, *ctors}))
                self._keys[relation] = KeyType(relation, every, value)
                self._reach(value)
            case RecordType(name, fields, args):
                if name:
                    self._reach_one(type, (name, args))
                for f in fields:
                    self._reach(f.type)
            case NewtypeType(name, inner, args):
                self._reach_one(type, (name, args))
                self._reach(inner)
            case SumType(name, ctors):
                if name and self._codec.form(type) in ("record", "choice"):
                    self._reach_sum(type)
                for c in ctors:
                    for f in c.fields:
                        self._reach(f.type)

    def _reach_one(self, type: Type, named: _Named) -> None:
        known = self._declared.setdefault(named, _Declared())
        if known.ctors or (known.one or type) != type:
            raise RefusedError(f'"{applied(*named)}" names two types')
        known.one = type

    def _reach_sum(self, type: SumType) -> None:
        known = self._declared.setdefault((type.name, type.args), _Declared())
        fields = any(c.fields for c in type.ctors)
        held = known.ctors if fields else {c.name: c for each in known.choices for c in each}
        tags = {c.tag: c for c in held.values()}
        for c in type.ctors:
            if (fields and known.one) or held.get(c.name, c) != c or tags.get(c.tag, c) != c:
                raise RefusedError(f'"{applied(type.name, type.args)}" names two types')
        if fields:
            held.update({c.name: c for c in type.ctors})
        else:
            known.choices.append(type.ctors)

    def _put(self, name: str, *statements: str) -> None:
        """Write the item `name`, refusing one that Python does not read."""
        code = "\n\n".join(statements)
        try:
            ast.parse(code)
        except (SyntaxError, RecursionError, MemoryError):
            raise RefusedError(f"the item {name} nests deeper than Python reads") from None
        self.items.append(code)

    def _host(self, name: str) -> str:
        """Returns a name for the host of `name` that no other host has."""
        host = f"_{name}"
        while host in self._hosts:
            host += "_"
        self._hosts.add(host)
        return host

    def _take(self, type: RecordType | SumType | NewtypeType, site: str = "", of: str = "") -> str:
        """
        Take the name of the item of `type`: `site` for an anonymous one, or its own after `of`.
        """
        if not type.name:
            kind = "record" if isinstance(type, RecordType) else "sum"
            return self._names.take(site, f"an anonymous {kind}")
        what = f'the type "{applied(type.name, type.args)}"'
        return self._names.take(of + local(type.name, what) + names_of(type.args), what)

    def _once(self, of: object, write: Callable[[], _Coded]) -> _Coded:
        """Returns the code of the item of `of`, which `write` writes the first time."""
        if of not in self._written:
            self._written[of] = write()
        return self._written[of]

    def _coded(self, type: Type, site: str) -> _Coded:
        """Returns the code of `type`, `site` the name of an anonymous type there."""
        match type:
            case Base():
                return _Coded(_BASE[type], f"_wire.{type.name}")
            case DecimalType(scale):
                self.uses.add(("decimal", "Decimal"))
                return _Coded("Decimal", f"_wire.decimal({scale})")
            case RecordType("", ()):
                return _Coded("None", "_wire.unit", plain=False)
            case RecordType(""):
                return self._record(type, site)
            case RecordType(name, _, args):
                return self._once((name, args), lambda: self._record(type, site))
            case SetType(element):
                held = self._coded(element, site)
                return _Coded(Group("list[", [held.type], "]"), _call("_wire.set", held.host))
            case KeyType(relation, ctors):
                every = self._keys[relation]
                key = self._once(every, lambda: self._key(every))
                if set(ctors) == set(every.ctors):
                    return key
                only = [str(c) for c in sorted(set(ctors))]
                return _Coded(key.type, _call(f"{flat(key.host)}.only", *only))
            case NewtypeType(name, _, args):
                return self._once((name, args), lambda: self._newtype(type))
            case SumType():
                return self._sum(type, site)

    def _fields(self, owner: str, fields: Sequence[Field]) -> tuple[list[Doc], Doc]:
        """Returns the fields of the class `owner` and the pattern that holds the host of each."""
        lines: list[Doc] = []
        hosts: list[Doc] = []
        hides = any(f.name in BUILTINS for f in fields)
        if hides:
            self.uses.add(("builtins", ""))
        for f in fields:
            spelled(f.name, f"a field of {owner}")
            if f.name in USED - BUILTINS:
                why = f"a field of {owner} takes the name {f.name}, which generated code uses"
                raise RefusedError(why)
            held = self._coded(f.type, owner + camel(f.name))
            lines.append([f"{f.name}: ", _qualified(held.type) if hides else held.type])
            hosts.append([f"{f.name}=", held.host, ".field"])
        self.uses.add(("dataclasses", "dataclass"))
        return lines, _call(owner, *hosts)

    def _record(self, type: RecordType, site: str) -> _Coded:
        name = self._take(type, site)
        lines, pattern = self._fields(name, type.fields)
        host = self._host(name)
        made = laid([f"{host} = ", _call("_wire.record", _quoted(type.name), pattern)])
        self._put(name, _dataclass(name, lines), made)
        return _Coded(name, host)

    def _key(self, type: KeyType) -> _Coded:
        what = f'the key of "{type.relation}"'
        name = self._names.take(camel(local(type.relation, what)) + "Key", what)
        lines, pattern = self._fields(name, [Field("value", type.value)])
        host = self._host(name)
        ctors = map(str, type.ctors)
        made = laid([f"{host} = ", _call("_wire.key", _quoted(type.relation), pattern, *ctors)])
        self._put(name, _dataclass(name, lines), made)
        return _Coded(name, host)

    def _newtype(self, type: NewtypeType) -> _Coded:
        name = self._take(type)
        held = self._coded(type.inner, f"{name}Value")
        host = self._host(name)
        args: list[Doc] = [_quoted(type.name), held.host]
        declared: Doc = [f"type {name} = ", held.type]
        if held.plain:
            self.uses.add(("typing", "NewType"))
            declared = [f"{name} = ", _call("NewType", _quoted(name), held.type)]
            args.append(name)
        made = laid([f"{host} = ", _call("_wire.newtype", *args)])
        self._put(name, f"{laid(declared)}\n{made}")
        return _Coded(name, host, plain=held.plain)

    def _sum(self, type: SumType, site: str) -> _Coded:
        only = [_quoted(type.ctors[0].name)] if len(type.ctors) == 1 else []
        match self._codec.form(type):
            case "bool":
                return _Coded("bool", _call("_wire.bool", *only))
            case "option":
                some = next((f.type for c in type.ctors for f in c.fields), None)
                if some is None:
                    return _Coded("None", "_wire.none()", plain=False)
                held = self._coded(some, site)
                if self._codec.nullable(some):
                    present: Doc = Group("adtb.Some[", [held.type], "]")
                    return _Coded(
                        [present, " | None"], _call("_wire.nested", held.host, *only), plain=False
                    )
                return _Coded(
                    [held.type, " | None"], _call("_wire.option", held.host, *only), plain=False
                )
        if not type.name:
            fields = any(c.fields for c in type.ctors)
            name = self._take(type, site)
            return self._variants(name, type) if fields else self._choices(name, type)
        known = self._declared[type.name, type.args]
        if any(c.fields for c in type.ctors) or known.holds(type.ctors):
            every = SumType(type.name, tuple(_by_tag(known.ctors.values())), type.args)
            whole = self._once(every, lambda: self._variants(self._take(every), every))
            return self._part(whole, every, type, lambda name, c: name + c)
        every = SumType(type.name, tuple(known.tags()), type.args)
        of = "Tag" if known.ctors or known.one else ""
        whole = self._once(every, lambda: self._choices(self._take(every, of=of), every))
        return self._part(whole, every, type, lambda name, c: f"{name}.{c}")

    def _part(
        self, whole: _Coded, every: SumType, type: SumType, member: Callable[[str, str], str]
    ) -> _Coded:
        """
        Returns the code of the part `type` of the sum `every`, `whole` its code and `member` the
        code of a constructor in the item of a name.
        """
        if len(type.ctors) == len(every.ctors):
            return whole
        ctors = [c.name for c in _by_tag(type.ctors)]
        name = flat(whole.type)
        held = [member(name, c) for c in ctors]

        def write() -> _Coded:
            host = self._host(name + "".join(ctors))
            of: Doc = " | ".join(held)
            if whole.plain:
                self.uses.add(("typing", "Literal"))
                of = Group("Literal[", held, "]")
            only = _call(f"{flat(whole.host)}.only", *held)
            self._put(name, laid([f"{host}: adtb.Host[", of, "] = ", only]))
            return _Coded(of, host, plain=False)

        return self._once((name, *ctors), write)

    def _variants(self, name: str, type: SumType) -> _Coded:
        """Write the item `name` of a sum of which a constructor has fields."""
        classes: list[str] = []
        names: list[str] = []
        cases: list[Doc] = []
        for c in type.ctors:
            what = f"the constructor {c.name} of {name}"
            names.append(self._names.take(name + spelled(c.name, what, upper=True), what))
            lines, pattern = self._fields(names[-1], c.fields)
            classes.append(_dataclass(names[-1], lines))
            cases.append(Group("(", [str(c.tag), _quoted(c.name), pattern], ")"))
        host = self._host(name)
        union: Doc = [f"type {name} = ", " | ".join(names)]
        if len(flat(union)) > WIDTH:
            union = [f"type {name} = ", Group("(", names, ")", " | ")]
        made = _call("_wire.sum", _quoted(type.name), *cases)
        made = laid([f"{host}: adtb.SumHost[{name}] = ", made])
        self._put(name, *classes, f"{laid(union)}\n{made}")
        return _Coded(name, host, plain=False)

    def _choices(self, name: str, type: SumType) -> _Coded:
        """Write the item `name` of a sum of constructors without fields."""
        lines = []
        for c in type.ctors:
            member = spelled(c.name, f"a constructor of {name}", upper=True)
            lines.append(f"    {member} = {c.tag}\n")
        self.uses.add(("enum", ""))
        host = self._host(name)
        made = laid([f"{host} = ", _call("_wire.choice", _quoted(type.name), name)])
        self._put(name, f"class {name}(enum.Enum):\n{''.join(lines)}", made)
        return _Coded(name, host)

    def call(self, call: BundleCall) -> None:
        """Write the function of `call`."""
        name = self._names.take(call.name, f'the {call.kind} "{call.name}"', upper=False)
        given: list[Doc] = []
        args: list[Doc] = []
        for p in call.params:
            spelled(p.name, f"a parameter of {name}")
            if any(p.name == other.name and p is not other for other in call.params):
                raise RefusedError(f"{name} has two parameters {p.name}")
            held = self._coded(p.type, f"{camel(name)}{camel(p.name)}Arg")
            given.append([f"{p.name}: ", held.type])
            args.append([held.host, _call(".arg", _quoted(p.name), p.name)])
        site = "Row" if isinstance(call.result, SetType) else "Value"
        result = self._coded(call.result, camel(name) + site)
        signature = Group(f"def {name}(", ["*", *given] if given else [], ")")
        returned = Group("adtb.Call[", [result.type], "]")
        made = _call("_wire.call", _quoted(call.kind), str(call.ordinal), result.host, *args)
        self._put(
            name,
            f"@adtb.Function\n{laid([signature, ' -> ', returned, ':'])}\n"
            f"    {laid(['return ', made], 4)}",
        )


def _pinned(version: Version) -> Doc:
    digits = _call("bytes.fromhex", _quoted(version.hash.hex()))
    return _call("adtb.Version", str(version.position), digits)


def _bound(binding: Binding) -> str:
    args: list[Doc] = [
        ["bundle=", _quoted(binding.bundle)],
        ["pins=", _pinned(binding.pins)],
        ["edition=", _quoted(binding.edition)],
    ]
    if binding.catalog is not None:
        args.append(["catalog=", _pinned(binding.catalog)])
    return laid(["BINDING = ", _call("adtb.Binding", *args)])


def generate(text: str) -> str:
    """
    Returns the Python source of the calls of the bundle the descriptor `text` states: the bundle's
    binding, then each call in ordinal order, after the types it is the first to reach, each type
    after those it names. Raises a RefusedError or a DescriptorError when it generates none.
    """
    bundle = read_bundle(text)
    known = edition(bundle.binding.edition)
    if known is None:
        raise AssertionError("the edition of a bundle read is implemented")
    limit = sys.getrecursionlimit()
    sys.setrecursionlimit(max(limit, _FRAMES))
    try:
        module = _Module(known.codec, bundle.calls)
        for call in bundle.calls:
            module.call(call)
    finally:
        sys.setrecursionlimit(limit)
    whole = sorted(of for of, name in module.uses if not name)
    imports = [f"import {of}" for of in whole]
    for of in sorted({of for of, name in module.uses if name}):
        names = sorted(name for held, name in module.uses if held == of)
        imports.append(f"from {of} import {', '.join(names)}")
    imports += ["", "import adtb"] if imports else ["import adtb"]
    binding = _bound(bundle.binding)
    if bundle.calls:
        binding += "\n\n_wire = adtb.Wire(BINDING)"
    code = "\n".join([_HEADER.format(written(bundle.binding.bundle)), *imports, "", binding])
    for item in module.items:
        apart = 1 if _is_plain(item) and _is_plain(code.rpartition("\n\n")[2]) else 2
        code += "\n" * (apart + 1) + item.rstrip()
    return code + "\n"


def _is_plain(code: str) -> bool:
    """Returns whether `code` neither begins with a class or a function nor holds part of one."""
    return not code.startswith(("@", "class ", "def ", " ", "\n"))
