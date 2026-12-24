import json
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Literal

from adtb.wiretype import array_of, decimal_of, members, text_of

VERSION = 6
"""The trace format version this runner reads."""


@dataclass(frozen=True, slots=True, kw_only=True)
class Op:
    """What every operation states."""

    kind: str
    line: int
    role: str
    bundle: str | None
    """The bundle its connection binds, None for an ad hoc session."""
    observed: bool
    """Whether the run in process observed an outcome, which a replay then states too."""


@dataclass(frozen=True, slots=True, kw_only=True)
class Bind:
    bundle: str
    pins: str
    hash: str


@dataclass(frozen=True, slots=True, kw_only=True)
class Connect(Op):
    bind: Bind | None


@dataclass(frozen=True, slots=True, kw_only=True)
class Close(Op):
    pass


@dataclass(frozen=True, slots=True, kw_only=True)
class Request(Op):
    txn: str | None
    request: int | None
    cancel: bool


@dataclass(frozen=True, slots=True, kw_only=True)
class Text(Request):
    text: str


@dataclass(frozen=True, slots=True, kw_only=True)
class CallOp(Request):
    name: str | None
    """None for an ordinal its bundle lacks."""
    ordinal: int
    args: bytes | None
    """The encodings of the arguments, None for a call of no arguments known."""
    values: object
    """The value JSON of the arguments by name."""


@dataclass(frozen=True, slots=True, kw_only=True)
class Begin(Op):
    txn: str
    read_only: bool
    deferrable: bool


@dataclass(frozen=True, slots=True, kw_only=True)
class Finish(Op):
    txn: str
    how: Literal["commit", "rollback"]


@dataclass(frozen=True, slots=True)
class Trace:
    case: str
    client_id: bytes
    passwords: dict[str, str]
    setup_roles: list[str]
    """The roles whose password the setup holds."""
    deploy: list[str]
    """The paths, under the trace's directory, of the bundle files the server deploys."""
    database: str
    settings: list[str]
    """The open settings of the server, `NAME=VALUE`."""
    slow: dict[str, str]
    """Why an operation may take long, by its line."""
    ops: list[Op]


def _flag(json: object, what: str) -> bool:
    if not isinstance(json, bool):
        raise ValueError(f"{what} is no boolean")
    return json


def _number(json: object, what: str) -> int:
    if type(json) is not int:
        raise ValueError(f"{what} is no integer")
    return json


def _maybe(json: object, what: str) -> str | None:
    return None if json is None else text_of(json, what)


def _unasked(json: object, what: str) -> None:
    """Fail unless `json`, which this runner does not send, asks for nothing."""
    if json is not None and json != []:
        raise ValueError(f"an operation states {what}, which this runner does not send")


_KEYS = {
    "connect": ("bind",),
    "close": (),
    "text": ("text", "params", "txn", "request", "cancel"),
    "call": ("name", "ordinal", "args", "args_value", "txn", "request", "cancel"),
    "begin": ("txn", "read_only", "deferrable"),
    "commit": ("txn", "request", "durability"),
    "rollback": ("txn",),
}
"""The members of each kind of operation beside those of every one."""


def _op_of(stated: object) -> Op:
    """Returns the operation `stated`, refusing a kind or a member this runner does not know."""
    kind = stated.get("op") if isinstance(stated, dict) else None
    if not isinstance(stated, dict) or not isinstance(kind, str) or kind not in _KEYS:
        raise ValueError(f"an operation is of no kind this runner makes: {kind}")
    observed = "expected" in stated
    every = ("op", "line", "role", "bundle", *_KEYS[kind], *(["expected"] if observed else []))
    o = members(stated, f"an operation {kind}", *every)
    made: dict[str, Any] = {
        "kind": kind,
        "line": _number(o["line"], "a line"),
        "role": text_of(o["role"], "a role"),
        "bundle": _maybe(o["bundle"], "a bundle"),
        "observed": observed,
    }
    match kind:
        case "connect":
            bind = None
            if o["bind"] is not None:
                held = members(o["bind"], "a bind", "bundle", "pins", "hash")
                bind = Bind(**{key: text_of(held[key], f"a bind's {key}") for key in held})
            return Connect(**made, bind=bind)
        case "close":
            return Close(**made)
        case "text" | "call":
            made["txn"] = _maybe(o["txn"], "a transaction")
            request = o["request"]
            made["request"] = None if request is None else decimal_of(request, "a request number")
            made["cancel"] = _flag(o["cancel"], "cancel")
            if made["cancel"] and request is not None:
                raise ValueError("an operation states a request number and a Cancel")
            if kind == "text":
                _unasked(o["params"], "parameters")
                return Text(**made, text=text_of(o["text"], "a text"))
            args = _maybe(o["args"], "arguments")
            return CallOp(
                **made,
                name=_maybe(o["name"], "a call's name"),
                ordinal=_number(o["ordinal"], "an ordinal"),
                args=None if args is None else bytes.fromhex(args),
                values=o["args_value"],
            )
        case "begin":
            read_only = _flag(o["read_only"], "read_only")
            deferrable = _flag(o["deferrable"], "deferrable")
            txn = text_of(o["txn"], "a transaction")
            return Begin(**made, txn=txn, read_only=read_only, deferrable=deferrable)
        case _:
            if kind == "commit":
                _unasked(o["request"], "a request number")
                _unasked(o["durability"], "a durability")
            how: Literal["commit", "rollback"] = "commit" if kind == "commit" else "rollback"
            return Finish(**made, txn=text_of(o["txn"], "a transaction"), how=how)


def read_trace(path: Path) -> Trace:
    """Returns the trace the file at `path` holds, refusing one of another format or version."""
    stated = json.loads(path.read_text(encoding="utf-8"))
    held = stated if isinstance(stated, dict) else {}
    version = held.get("version")
    if held.get("format") != "adtb-trace" or type(version) is not int or version != VERSION:
        raise ValueError(f"the trace is not adtb-trace version {VERSION}")
    top = members(
        held,
        "a trace",
        *["format", "version", "case", "client_id", "passwords", "setup_roles", "deploy"],
        *["database", "settings", "cut", "left_out", "typed", "slow", "ops"],
    )

    def texts(key: str) -> list[str]:
        return [text_of(each, f"one of {key}") for each in array_of(top[key], key)]

    def named(key: str) -> dict[str, str]:
        if not isinstance(top[key], dict):
            raise ValueError(f"{key} is no object")
        return {name: text_of(each, f"one of {key}") for name, each in top[key].items()}

    return Trace(
        case=text_of(top["case"], "case"),
        client_id=bytes.fromhex(text_of(top["client_id"], "client_id")),
        passwords=named("passwords"),
        setup_roles=texts("setup_roles"),
        deploy=texts("deploy"),
        database=text_of(top["database"], "database"),
        settings=texts("settings"),
        slow=named("slow"),
        ops=[_op_of(each) for each in array_of(top["ops"], "ops")],
    )
