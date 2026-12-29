from collections.abc import Callable, Mapping
from pathlib import Path
from typing import Any

import adtb
from adtb.wire import whole, written
from adtb.wiretype import write_type

from .generated import Generated
from .render import Json, render
from .trace import Begin, Bind, CallOp, Close, Connect, Finish, Op, Request, Text, Trace

type _Key = tuple[str, str | None]
"""A connection: its role and the bundle it binds."""
type _Make = Callable[[adtb.Client, dict[str, Any]], Json]
"""Makes a request on a client with its options. Returns its outcome."""


class _UnsentError(Exception):
    """The client refused a request before it sent any of it."""


def _broke(error: BaseException | None) -> bool:
    """Returns whether the server broke the protocol, which `error` or what caused it says."""
    return error is not None and (
        isinstance(error, adtb.MalformedError) or _broke(error.__cause__)
    )


def _stalled(error: adtb.AdtbError) -> bool:
    """Returns whether the server answered nothing for as long as the client waits."""
    return isinstance(error, adtb.ConnectionLostError | adtb.ConnectError) and (
        error.reason == "timeout"
    )


def _refused(error: adtb.AdtbError) -> Json:
    """Returns the outcome of an operation that raised `error`. Raises it when it says of none."""
    match error:
        case adtb.ServerError():
            value = error.value.hex()
            return {"failed": {"value": value, "class": error.kind, "reason": error.reason}}
        case adtb.RefusedError():
            return {"unbound": error.reason}
        case _:
            raise error


def _done(items: list[Json], end: adtb.End) -> Json:
    at = end.commit or end.snapshot
    completion: Json = "neither"
    if at is not None:
        completion = {"read" if end.commit is None else "commit": [str(at.epoch), str(at.lsn), str(at.history)]}
    return {"done": {"items": items, "completion": completion, "attempts": end.attempts}}


def _described(type: adtb.Type, *, ordered: bool) -> str:
    """Returns the body of a ResultType of `type` in hexadecimal."""
    return (written(lambda w: write_type(w, type)) + bytes([ordered])).hex()


def _left(client: adtb.Client) -> None:
    """
    Say Goodbye on `client`, whose connection the server may have ended before. Raises when the
    server broke the protocol, before the Goodbye or after, and when it does not close the
    connection.
    """
    try:
        client.goodbye()
    except adtb.AdtbError as e:
        if _stalled(e) or _broke(e):
            raise


class Conns:
    """The connections of one replay by role and bundle, and its open transactions by name."""

    def __init__(
        self, unix: Path, trace: Trace, bundles: Mapping[str, Generated], timeout: float
    ) -> None:
        self.sent: set[str] = set()
        """The messages the server answered, by the names of the parity table."""
        self.calls = 0
        """The calls made by generated code."""
        self._unix = unix
        self._trace = trace
        self._bundles = bundles
        self._timeout = timeout
        self._open: dict[_Key, adtb.Client] = {}
        self._failed: dict[_Key, Json] = {}
        """The outcome of each connect that failed."""
        self._txns: dict[str, tuple[int, _Key]] = {}
        self._proven = set(trace.setup_roles)
        """The roles whose password is set."""

    def made(self, op: Op) -> dict[str, Json]:
        """
        Make `op`. Returns its outcome and, of a call, the encoding of the arguments sent. Raises
        when it has no reply in time and when generated code reads its arguments otherwise than it
        states.
        """
        key = op.role, op.bundle
        match op:
            case Connect():
                return {"outcome": self._connect(key, op.bind)}
            case Close():
                self._leave(key)
                return {"outcome": "bound"}
            case Begin():
                return {"outcome": self._on(key, lambda c: self._begin(c, key, op))}
            case Text():
                return {"outcome": self._requested(key, op, lambda c, o: self._text(c, op, o))}
            case CallOp():
                args, make = self._called(op)
                return {"args": args, "outcome": self._requested(key, op, make)}
            case Finish():
                return {"outcome": self._finish(op)}
            case _:
                raise AssertionError(f"an operation of the kind {op.kind}")

    def left(self) -> None:
        """Say Goodbye on every connection open."""
        while self._open:
            _left(self._open.popitem()[1])

    def closed(self) -> None:
        """Close every connection open."""
        while self._open:
            self._open.popitem()[1].close()

    def _leave(self, key: _Key) -> None:
        client = self._open.pop(key, None)
        if client is not None:
            _left(client)

    def _on(self, key: _Key, run: Callable[[adtb.Client], Json]) -> Json:
        """Returns the outcome of `run` on the connection `key`, or of the connect that failed."""
        client = self._open.get(key)
        if client is None:
            if key not in self._failed:
                raise ValueError("no connection is open")
            return self._failed[key]
        try:
            return run(client)
        except _UnsentError:
            return "unsent"
        except adtb.AdtbError as e:
            return _refused(e)

    def _answered[T](self, messages: list[str], ask: Callable[[], T]) -> T:
        """
        Make the request `ask` makes, counting `messages` once the server answers what they make up.
        Raises an _UnsentError when the client refuses it.
        """
        try:
            got = ask()
        except adtb.EncodeError as e:
            raise _UnsentError from e
        except (adtb.ServerError, adtb.RefusedError, adtb.IncompleteError):
            self.sent.update(messages)
            raise
        self.sent.update(messages)
        return got

    def _requested(self, key: _Key, op: Request, make: _Make) -> Json:
        """Returns the outcome of `make` on the connection of `op`, in the transaction it names."""
        if op.txn is None:
            return self._on(key, lambda c: make(c, {}))
        if op.txn not in self._txns:
            raise ValueError(f"no transaction {op.txn} is open")
        txn, key = self._txns[op.txn]
        return self._on(key, lambda c: make(c, {"txn": txn}))

    def _begin(self, c: adtb.Client, key: _Key, op: Begin) -> Json:
        message = "Begin in an ad hoc session" if op.bundle is None else "Begin"
        options: adtb.BeginOptions = {"read_only": op.read_only, "deferrable": op.deferrable}
        self._txns[op.txn] = self._answered([message], lambda: c.begin(**options)), key
        return "opened"

    def _finish(self, op: Finish) -> Json:
        if op.txn not in self._txns:
            raise ValueError(f"no transaction {op.txn} is open")
        txn, key = self._txns.pop(op.txn)

        def finish(c: adtb.Client) -> Json:
            if op.how == "commit":
                return _done([], self._answered(["Commit"], lambda: c.commit(txn)))
            return _done([], self._answered(["Rollback"], lambda: c.rollback(txn)))

        return self._on(key, finish)

    def _text(self, c: adtb.Client, op: Text, options: dict[str, Any]) -> Json:
        def ask() -> adtb.TextReply:
            if op.request is not None:
                numbers = adtb.Numbers(op.request - 1)
                return c.send(c.text_request(numbers, op.text, **options))
            return c.start_text(op.text, cancelled=op.cancel, **options).result()

        messages = ["CallText" if op.txn is None else "CallText with txn"]
        reply = self._answered(messages + ["Cancel"] * op.cancel, ask)
        codec = c.edition.codec
        items: list[Json] = []
        for r in reply.results:
            rows: list[Json] = [
                {"bytes": c.encode(r.type, row).hex(), "value": render(codec, r.type, row)}
                for row in r.rows
            ]
            items.append(
                {
                    "result_type": _described(r.type, ordered=r.ordered),
                    "ordered": r.ordered,
                    "type": _described(r.type, ordered=False),
                    "unread": None,
                    "rows": rows,
                }
            )
        return _done(items, reply.end)

    def _bundle(self, name: str | None) -> Generated:
        if name is None or name not in self._bundles:
            raise ValueError(f"the trace describes no bundle {name}")
        return self._bundles[name]

    def _called(self, op: CallOp) -> tuple[str | None, _Make]:
        """Returns the encoding of the arguments of `op` and what makes it with them."""
        messages = ["Call" if op.txn is None else "Call with txn"] + ["Cancel"] * op.cancel
        bundle = self._bundle(op.bundle)
        found = bundle.calls.get(op.ordinal)
        name = found.stated.name if found is not None else None
        if name != op.name:
            raise ValueError(f"the ordinal {op.ordinal} is {name}, not {op.name}")
        if found is None:
            # No code is generated for a call its bundle lacks, which the server is to refuse.
            def unknown(c: adtb.Client, options: dict[str, Any]) -> Json:
                unit = adtb.RecordType("", ())
                sent, asked = op.args or b"", {"cancelled": op.cancel, **options}
                self._answered(
                    messages, lambda: c.start_call(op.ordinal, sent, unit, **asked).result()
                )
                raise ValueError("a call its bundle lacks is answered")

            return None if op.args is None else op.args.hex(), unknown
        edition = next(e for e in adtb.EDITIONS if e.name == bundle.binding.edition)
        codec, stated = edition.codec, found.stated
        hosts = {arg.name: arg.host for arg in found.call.args}
        given = whole(op.args or b"", lambda r: {name: h.read(r) for name, h in hosts.items()})
        read = {p.name: render(codec, p.type, given[p.name]) for p in stated.params}
        if read != op.values:
            raise ValueError(f"the arguments read {read}, not {op.values}")
        call = found.function.of(**given)
        host = call.result.element if isinstance(call.result, adtb.SetHost) else call.result
        element = stated.result
        if isinstance(element, adtb.SetType):
            element = element.element

        def item(rows: list[Any]) -> Json:
            held: list[Json] = [
                {"bytes": host.encode(row).hex(), "value": render(codec, element, row)}
                for row in rows
            ]
            of = _described(host.type, ordered=False)
            return {"result_type": None, "ordered": None, "type": of, "unread": None, "rows": held}

        def ask(c: adtb.Client, options: dict[str, Any]) -> adtb.Returned[Any]:
            if op.request is not None:
                return c.send(c.request(adtb.Numbers(op.request - 1), call, **options))
            if op.cancel:
                return c.start(call, cancelled=True, **options).result()
            return c.run(call, **options) if options else found.function(c, **given)

        def make(c: adtb.Client, options: dict[str, Any]) -> Json:
            self.calls += 1
            try:
                returned = self._answered(messages, lambda: ask(c, options))
            except adtb.IncompleteError as e:
                return _done([item(e.rows)], e.end)
            is_set = isinstance(call.result, adtb.SetHost)
            return _done([item(returned.value if is_set else [returned.value])], returned.end)

        return call.encoded().hex(), make

    def _connect(self, key: _Key, bind: Bind | None) -> Json:
        self._leave(key)
        self._failed.pop(key, None)
        role = key[0]
        self._prove(role)
        try:
            if bind is None:
                self._open[key] = self._answered([], lambda: self._dial(role))
            else:
                binding = self._binding(bind)
                self._open[key] = self._answered(
                    ["Hello binding"], lambda: self._dial(role, binding)
                )
        except _UnsentError:
            self._failed[key] = "unsent"
            return "unsent"
        except adtb.AdtbError as e:
            self._failed[key] = _refused(e)
            return self._failed[key]
        return "bound"

    def _binding(self, bind: Bind) -> adtb.Binding:
        """
        Returns the generated binding of the bundle `bind` names, which is to be at its version, or
        what `bind` states of a bundle no server has, for which nothing is generated.
        """
        stated = adtb.Version(int(bind.pins), bytes.fromhex(bind.hash))
        if bind.bundle not in self._bundles:
            return adtb.Binding(bind.bundle, stated, adtb.EDITIONS[-1].name)
        binding = self._bundles[bind.bundle].binding
        if binding.pins != stated:
            raise ValueError(f"the code binds {bind.bundle} at another version than the trace")
        return binding

    def _password(self, role: str) -> str:
        if role not in self._trace.passwords:
            raise ValueError(f"the trace states no password of {role}")
        return self._trace.passwords[role]

    def _dial(self, role: str, binding: adtb.Binding | None = None) -> adtb.Client:
        return adtb.connect(
            adtb.Unix(self._unix),
            role=role,
            auth=adtb.Password(self._password(role)),
            binding=binding,
            client_id=self._trace.client_id,
            timeout=self._timeout,
        )

    def _prove(self, role: str) -> None:
        """Set the password of `role`, unless the setup holds it, as the schema owner."""
        if role in self._proven:
            return
        owner = self._dial("owner")
        try:
            password = adtb.Param("p", adtb.Base.Text, self._password(role))
            owner.text(f"alter role {role} password p", [password])
            _left(owner)
        finally:
            owner.close()
        self._proven.add(role)
