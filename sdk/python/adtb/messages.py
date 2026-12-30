import enum
import re
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from typing import Any, Literal, TypedDict

from .errors import EncodeError, MalformedError, RefusedError
from .temporal import Duration, Instant
from .value import Codec, Value
from .wire import Position, Reader, Version, Writer, integer, whole, written
from .wiretype import Type, write_type

_PROTOCOL = (2, 0)
"""The one protocol version this client speaks, its major and its minor number."""

_VERSIONS = re.compile(
    r"\d+\.\d+\.\.\d+\.\d+"
    r"(, and the client offers \d+\.\d+\.\.\d+\.\d+: upgrade the (client|server))?",
    re.ASCII,
)
"""
What a refusal of the protocol states: the range of the server and, but from one of protocol 1.0, the
one it was offered and the side to upgrade.
"""

HANDSHAKE_FRAME = 16384
"""The largest frame body before Ready, and the least a peer may state it accepts."""

LEAST_CREDIT = 16384
"""The least result credit a request grants."""


class Sent(enum.IntEnum):
    """The messages this client sends."""

    HELLO = 0x01
    AUTH_RESPONSE = 0x02
    PING = 0x03
    CANCEL = 0x04
    CREDIT = 0x05
    GOODBYE = 0x06
    CALL = 0x10
    CALL_TEXT = 0x11
    BEGIN = 0x12
    COMMIT = 0x13
    ROLLBACK = 0x14


class Got(enum.IntEnum):
    """The messages this client accepts."""

    AUTH_CHALLENGE = 0x40
    READY = 0x41
    PONG = 0x42
    PUSH = 0x43
    RESULT_TYPE = 0x50
    ROWS = 0x51
    END = 0x54
    ERROR = 0x55
    TXN_OPENED = 0x56


@dataclass(frozen=True, slots=True)
class Binding:
    """The bundle a connection binds: `bundle` is `FAMILY-VERSION`, `pins` the version it pins."""

    bundle: str
    pins: Version
    edition: str
    catalog: Version | None = None


type Kind = Literal["query", "txn", "fn"]
"""What a callable of a bundle is."""


@dataclass(frozen=True, slots=True, kw_only=True)
class Hello:
    max_frame: int
    client_id: bytes
    client_name: str
    database: str
    binding: Binding | None
    mechanism: str
    role: str
    initial: bytes
    edition: str
    """The edition an ad hoc session asks for. A bound one has its bundle's."""


class _About:
    """Makes an EncodeError raised under it say that it is about `where`."""

    def __init__(self, where: str) -> None:
        self._where = where

    def __enter__(self) -> None:
        pass

    def __exit__(self, _: object, error: BaseException | None, __: object) -> None:
        if isinstance(error, EncodeError):
            error.within(self._where)


def write_hello(hello: Hello) -> bytes:
    w = Writer()
    for number in _PROTOCOL * 2:
        w.unsigned(number, 2)
    # No feature and no codec.
    w.raw(b"\0\0")
    w.unsigned(hello.max_frame, 4)
    w.raw(hello.client_id)
    with _About("client_name"):
        w.text(hello.client_name)
    with _About("database"):
        w.text(hello.database)
    binding = hello.binding
    w.unsigned(int(binding is not None), 1)
    if binding is not None:
        with _About("the binding"):
            w.text(binding.bundle)
            w.version(binding.pins)
            w.optional(binding.catalog, w.version)
    w.text(hello.mechanism)
    with _About("role"):
        w.text(hello.role)
    w.blob(hello.initial)
    edition = written(lambda v: v.text(hello.edition))
    w.options([] if binding is not None else [(1, edition)])
    return bytes(w.data)


@dataclass(frozen=True, slots=True, kw_only=True)
class Ready:
    """
    What the server states once it accepts a connection: `server` is its release, `lease_until`
    when the bound bundle's lease expires.
    """

    max_frame: int
    max_streams: int
    connection: int
    server: str
    edition: str
    lease_until: Instant | None
    stream_idle: Duration
    txn_limit: Duration | None
    idle_limit: Duration | None


def read_ready(body: bytes) -> tuple[Ready, bytes]:
    """Returns the Ready `body` holds and its SCRAM server-final message."""

    def read(r: Reader) -> tuple[Ready, bytes]:
        if (r.unsigned(2), r.unsigned(2)) != _PROTOCOL:
            raise MalformedError("the server chose a protocol version not offered")
        if r.count():
            raise MalformedError("the server grants a feature not asked for")
        if r.text():
            raise MalformedError("the server chose a codec not offered")
        max_frame = r.unsigned(4)
        if max_frame < HANDSHAKE_FRAME:
            raise MalformedError(f"the server accepts frames of less than {HANDSHAKE_FRAME} bytes")
        max_streams, connection = r.unsigned(4), r.unsigned(8)
        server, edition, final = r.text(), r.text(), r.blob()
        ready = Ready(
            max_frame=max_frame,
            max_streams=max_streams,
            connection=connection,
            server=server,
            edition=edition,
            lease_until=r.optional(lambda: Instant(r.signed(8))),
            stream_idle=Duration(r.signed(8)),
            txn_limit=r.optional(lambda: Duration(r.signed(8))),
            idle_limit=r.optional(lambda: Duration(r.signed(8))),
        )
        r.options()
        return ready, final

    return whole(body, read)


_REFUSALS = (
    "UnsupportedProtocol",
    "AuthFailed",
    "Overloaded",
    "Malformed",
    "UnknownBundle",
    "VersionMismatch",
    "Retired",
    "BundleExpired",
    "Denied",
    "BundleSuperseded",
    "UnknownDatabase",
    "CatalogMismatch",
    "EditionLocked",
    "UnknownEdition",
    "Shutdown",
    "Serialization",
    "SafePointTimeout",
    "StreamIdle",
    "FileChanged",
    "Fenced",
    "ReplayConflict",
    "Internal",
)
"""The reason of each code of an Error before Ready, the first at code 1."""


def read_refusal(body: bytes) -> RefusedError:
    """Returns the refusal the body of an Error before Ready holds."""
    code, detail = whole(body, lambda r: (r.unsigned(2), r.text()))
    if not 1 <= code <= len(_REFUSALS):
        raise MalformedError("a refusal's code is unknown")
    reason = _REFUSALS[code - 1]
    shown = ""
    if reason == "UnsupportedProtocol":
        versions = _VERSIONS.fullmatch(detail)
        own = "this client speaks {}.{}".format(*_PROTOCOL)
        if versions is None:
            shown = own
        elif versions[1]:
            shown = versions[0]
        else:
            shown = f"{versions[0]}, and {own}: upgrade the server"
    return RefusedError(code, reason, detail, shown)


@dataclass(frozen=True, slots=True)
class End:
    """
    How a request ended: `rows` counts the result elements sent, `attempts` the times the server
    ran the call, `commit` is the commit position of one that committed and `snapshot` the position
    a call that only read was evaluated at. `incomplete` says that the call took effect but not
    every row was sent.
    """

    rows: int
    attempts: int
    commit: Position | None
    snapshot: Position | None
    incomplete: bool


def read_end(body: bytes) -> End:
    def read(r: Reader) -> End:
        rows, attempts = r.unsigned(8), r.uvarint()
        commit, snapshot = r.optional(r.position), r.optional(r.position)
        incomplete = r.options(1).get(1)
        if attempts == 0:
            raise MalformedError("an End counts no attempt")
        if incomplete:
            raise MalformedError("the option incomplete of an End holds a value")
        return End(rows, attempts, commit, snapshot, incomplete is not None)

    return whole(body, read)


def read_txn(body: bytes) -> int:
    """Returns the transaction id the body of a TxnOpened holds."""
    txn = whole(body, lambda r: r.signed(8))
    if txn <= 0:
        raise MalformedError("a transaction id is not positive")
    return txn


type Durability = Literal["local", "quorum"]


class RunOptions(TypedDict, total=False):
    """
    What a call and an interactive transaction may both ask for. `principal` is the encoding of the
    end user's principal, a value of the schema's `Principal`. `after` reads no snapshot older than
    that commit. `priority` is from 0 to 255, higher first.
    """

    deadline: Instant | None
    principal: bytes | None
    durability: Durability | None
    after: Position | None
    limit: Duration | None
    priority: int | None


class TextOptions(RunOptions, total=False):
    """
    `txn` is the interactive transaction to run in, which excludes `principal`, `durability` and
    `after`, and `trace` the W3C `traceparent` of the caller's span.
    """

    txn: int | None
    trace: str | None


class CallOptions(TextOptions, total=False):
    """`retry` is the most reruns of a registered transaction, which `txn` excludes."""

    retry: int | None


class BeginOptions(RunOptions, total=False):
    """`deferrable` waits for a safe snapshot, with `read_only`."""

    read_only: bool
    deferrable: bool


type _Put = Callable[[Writer, Any], object]


def _u64(w: Writer, value: int) -> None:
    w.unsigned(value, 8)


def _micros(kind: type[Instant] | type[Duration]) -> _Put:
    def put(w: Writer, value: object) -> None:
        if not isinstance(value, kind):
            raise EncodeError(f"the value is no {kind.__name__}")
        w.signed(value.micros, 8)

    return put


def _durable(w: Writer, value: object) -> None:
    if value not in ("local", "quorum"):
        raise EncodeError("the value is neither local nor quorum")
    w.unsigned(int(value == "quorum"), 1)


def _set(_: Writer, value: object) -> None:
    if value is not True:
        raise EncodeError("the value is no bool")


_ALONE = ("principal", "durability", "after", "retry", "request")
"""The options a call in an interactive transaction does not take."""

_TEXT: dict[str, tuple[int, _Put]] = {
    "txn": (1, _u64),
    "request": (2, _u64),
    "deadline": (3, _micros(Instant)),
    "trace": (4, Writer.text),
    "principal": (5, Writer.raw),
    "durability": (6, _durable),
    "after": (7, Writer.position),
    "limit": (8, _micros(Duration)),
    "priority": (9, lambda w, n: w.unsigned(n, 1)),
}
_CALL: dict[str, tuple[int, _Put]] = {
    **_TEXT,
    "retry": (10, lambda w, n: w.uvarint(integer(n, 0, 0xFFFF_FFFF, "a retry"))),
}
_BEGIN: dict[str, tuple[int, _Put]] = {
    "read_only": (1, _set),
    "deadline": (2, _micros(Instant)),
    "principal": (3, Writer.raw),
    "durability": (4, _durable),
    "after": (5, Writer.position),
    "deferrable": (6, _set),
    "limit": (7, _micros(Duration)),
    "priority": (8, lambda w, n: w.unsigned(n, 1)),
}
_COMMIT: dict[str, tuple[int, _Put]] = {"request": (1, _u64), "durability": (2, _durable)}


def _options(w: Writer, table: dict[str, tuple[int, _Put]], given: Mapping[str, object]) -> None:
    """
    Append the option list of `given`. `table` holds the key of each option and what writes its
    value, by increasing key. None, and False for a flag, leave an option out.
    """
    held = []
    for name, (key, put) in table.items():
        value = given.get(name)
        if value is None or (value is False and put is _set):
            continue
        one = Writer()
        with _About(f"the option {name}"):
            put(one, value)
        held.append((key, bytes(one.data)))
    w.options(held)


def _request(
    w: Writer,
    table: dict[str, tuple[int, _Put]],
    given: Mapping[str, object],
    request: int | None,
) -> None:
    known = [name for name in table if name != "request"]
    if not given.keys() <= set(known):
        raise EncodeError(f"the options of this request are {', '.join(known)}")
    held = given if request is None else {**given, "request": request}
    if held.get("txn") is not None and any(held.get(name) is not None for name in _ALONE):
        raise EncodeError(f"a call in a transaction takes none of {', '.join(_ALONE)}")
    _options(w, table, held)


def write_call(
    ordinal: int, args: bytes, credit: int, options: CallOptions, request: int | None = None
) -> bytes:
    """Returns the body of a Call of `ordinal` with the concatenated encodings `args`."""
    w = Writer()
    w.uvarint(integer(ordinal, 0, 0xFFFF_FFFF, "an ordinal"))
    w.unsigned(0, 1)
    w.unsigned(credit, 8)
    with _About("the arguments"):
        w.blob(args)
    _request(w, _CALL, options, request)
    return bytes(w.data)


@dataclass(frozen=True, slots=True)
class Param:
    """A parameter of ad hoc text: its name, its type and a value of the type."""

    name: str
    type: Type
    value: Value


def write_text(
    text: str,
    params: Sequence[Param],
    codec: Codec,
    credit: int,
    options: TextOptions,
    request: int | None = None,
) -> bytes:
    w = Writer()
    with _About("the text"):
        w.text(text)
    w.unsigned(0, 1)
    w.unsigned(credit, 8)
    w.uvarint(len(params))
    for place, param in enumerate(params):
        with _About(f"the name of the parameter {place}"):
            w.text(param.name)
        with _About(f"the type of the parameter {param.name}"):
            write_type(w, param.type)
        with _About(f"the parameter {param.name}"):
            codec.writer(param.type)(w, param.value)
    _request(w, _TEXT, options, request)
    return bytes(w.data)


def write_begin(options: BeginOptions) -> bytes:
    w = Writer()
    _request(w, _BEGIN, options, None)
    return bytes(w.data)


def write_commit(txn: int, durability: Durability | None, request: int | None = None) -> bytes:
    w = Writer()
    with _About("the transaction"):
        w.unsigned(txn, 8)
    _options(w, _COMMIT, {"request": request, "durability": durability})
    return bytes(w.data)
