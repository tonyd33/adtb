import math
from collections.abc import Callable, Sequence
from dataclasses import dataclass, field
from types import TracebackType
from typing import Any, Self, Unpack

from .cert import end_point
from .connection import Address, Connection, Unix, as_connect_error, certificate_of, dial
from .edition import EDITIONS, Edition, edition
from .errors import (
    AdtbError,
    ConnectError,
    ConnectionLostError,
    EncodeError,
    ServerError,
    UnsettledError,
)
from .frames import MOST_BUFFERED
from .host import Call, Returned, Returning
from .messages import (
    HANDSHAKE_FRAME,
    LEAST_CREDIT,
    BeginOptions,
    Binding,
    CallOptions,
    Durability,
    End,
    Hello,
    Param,
    Ready,
    Sent,
    TextOptions,
    write_begin,
    write_call,
    write_commit,
    write_hello,
    write_text,
)
from .protocol import Protocol, Reply
from .request import (
    Answered,
    called,
    CallReply,
    Collector,
    Ended,
    Numbers,
    Opened,
    Request,
    TextReply,
)
from .scram import Scram
from .value import Codec, Value
from .wire import SURROGATE, integer, written
from .wiretype import Type

_NO_CLIENT = bytes(16)
_LONGEST_WAIT = 1_000_000


@dataclass(frozen=True, slots=True)
class Password:
    """
    Proves the role by SCRAM-SHA-256: over TLS bound to the channel, over a Unix socket, which has
    none, unbound.
    """

    password: str = field(repr=False)


@dataclass(frozen=True, slots=True)
class Certificate:
    """Proves the role by the client's certificate of the TLS handshake."""


@dataclass(frozen=True, slots=True)
class Peer:
    """Proves the role by the user this process runs as, over a Unix socket."""


type Auth = Password | Certificate | Peer


class Pending[T]:
    """A request sent whose reply may not have come."""

    def __init__(self, connection: Connection, stream: int, reply: Reply[T]) -> None:
        self._connection = connection
        self._stream = stream
        self._reply = reply

    def result(self) -> T:
        """Wait for the reply and return it, or raise why there is none."""
        self._connection.wait(self._reply)
        return self._reply.get()

    def cancel(self) -> None:
        """Send Cancel, nothing once the reply has come. Another thread may wait for the reply."""
        self._connection.push(lambda protocol: protocol.cancel(self._stream))


@dataclass(frozen=True, slots=True)
class Committed[T]:
    """What an interactive transaction returned, and how many it took."""

    value: T
    end: End
    attempts: int


def _bounded(n: object, low: int, high: int, what: str) -> int:
    try:
        return integer(n, low, high, what)
    except EncodeError as e:
        why = str(e)
    raise ConnectError("options", why)


def _asked(binding: Binding | None, name: str | None) -> Edition:
    """Returns the edition to ask for, refusing one this client has no descriptor of."""
    if binding is not None and not isinstance(binding, Binding):
        raise ConnectError("options", "the binding is no Binding")
    if binding is not None and name is not None:
        raise ConnectError("options", "a bound connection has the edition of its bundle")
    name = binding.edition if binding is not None else name
    found = EDITIONS[-1] if name is None else edition(name)
    if found is None:
        known = ", ".join(e.name for e in EDITIONS)
        raise ConnectError("edition", f"this client implements the editions {known} alone")
    return found


def _check(auth: Auth) -> None:
    if not isinstance(auth, Password | Certificate | Peer):
        raise ConnectError("options", "the auth is no Password, Certificate or Peer")
    if isinstance(auth, Password):
        if not isinstance(auth.password, str) or SURROGATE.search(auth.password):
            raise ConnectError("options", "the password is no text")


def connect(
    address: Address,
    *,
    role: str,
    auth: Auth,
    binding: Binding | None = None,
    edition: str | None = None,
    database: str = "",
    client_id: bytes = _NO_CLIENT,
    client_name: str = "adtb-python",
    max_frame: int = 65536,
    credit: int = 1 << 24,
    timeout: float = 30.0,
) -> "Client":
    """
    Connect and wait for Ready. The client says Goodbye at the end of a `with` block.

    - `binding`: the bundle to bind, none for an ad hoc session.
    - `edition`: the edition an ad hoc session asks for, the newest this client implements by
      default.
    - `database`: the database served, the listener's default when empty.
    - `client_id`: the 16 bytes of the client instance's id, which a request number needs.
    - `max_frame`: the largest frame body to accept, from 16384 to 2^26, the most a message holds.
    - `credit`: the result credit each request grants first, at least 16384: the bytes of its result
      that may be on their way at once. A row larger than it arrives in parts.
    - `timeout`: the seconds to connect within, and how long to wait for the server's next byte
      before ending the connection. The wait runs from the last byte received or, when no thread
      waited then, from the first that did since.

    Raises a ConnectError when no connection is made, a RefusedError when the server refuses the
    handshake, an EncodeError for an option that is no text and a MalformedError when the server
    breaks the protocol.
    """
    known = _asked(binding, edition)
    _bounded(max_frame, HANDSHAKE_FRAME, MOST_BUFFERED, "max_frame")
    _bounded(credit, LEAST_CREDIT, (1 << 63) - 1, "credit")
    if not isinstance(timeout, int | float) or not 0 < timeout <= _LONGEST_WAIT:
        raise ConnectError("options", f"timeout is no number above 0 and up to {_LONGEST_WAIT}")
    if not isinstance(client_id, bytes) or len(client_id) != 16:
        raise ConnectError("options", "client_id is no 16 bytes")
    _check(auth)
    sock = dial(address, timeout)
    try:
        scram = None
        if isinstance(auth, Password):
            channel = None
            if not isinstance(address, Unix):
                channel = end_point(certificate_of(sock))
                if channel is None:
                    why = "the server's certificate names no hash this client knows"
                    raise ConnectError("unbindable", why)
            scram = Scram(auth.password, channel)
        mechanism = "certificate" if isinstance(auth, Certificate) else "peer"
        hello = Hello(
            max_frame=max_frame,
            client_id=client_id,
            client_name=client_name,
            database=database,
            binding=binding,
            mechanism=scram.mechanism if scram else mechanism,
            role=role,
            initial=scram.first() if scram else b"",
            edition=known.name,
        )
        protocol = Protocol(write_hello(hello), max_frame, known, scram)
        connection = Connection(sock, protocol, timeout)
    except BaseException:
        sock.close()
        raise
    try:
        connection.handshake()
    except BaseException:
        connection.push(lambda p: p.end(_closed()))
        raise
    if protocol.ended is not None:
        raise as_connect_error(protocol.ended)
    if protocol.ready is None:
        raise AssertionError("a handshake that did not end is Ready")
    return Client(connection, protocol.ready, known, credit, client_id, binding)


def _closed() -> ConnectionLostError:
    return ConnectionLostError("closed", "the client closed the connection")


class Client:
    """
    A connection after Ready, which `connect` makes. Its requests run at once, each on a stream of
    its own, and any thread may make one. A reply is read while some thread waits for one, so wait
    for each request started.
    """

    def __init__(
        self,
        connection: Connection,
        ready: Ready,
        edition: Edition,
        credit: int,
        client_id: bytes,
        binding: Binding | None,
    ) -> None:
        self.ready = ready
        self.edition = edition
        """The edition of the prelude sums and errors the connection receives."""
        self._connection = connection
        self._credit = credit
        self._client_id = client_id
        self._binding = binding

    def __enter__(self) -> Self:
        return self

    def __exit__(
        self, kind: type[BaseException] | None, _: BaseException | None, __: TracebackType | None
    ) -> None:
        try:
            if kind is None and not self.closed:
                self.goodbye()
        finally:
            self.close()

    @property
    def closed(self) -> bool:
        """Whether the connection has ended, as far as a thread that waited has seen."""
        return self._connection.ended

    def encode(self, type: Type, value: Value) -> bytes:
        """Returns the encoding of `value`, a host value of `type`."""
        write = self.edition.codec.writer(type)
        return written(lambda w: write(w, value))

    def _start[T](
        self, kind: Sent, body: bytes, collector: Collector[T], *, cancelled: bool = False
    ) -> Pending[T]:
        stream, reply = self._connection.act(
            lambda protocol: protocol.request(kind, body, collector, cancelled=cancelled)
        )
        return Pending(self._connection, stream, reply)

    def _args(self, call: Call[Any]) -> bytes:
        """Returns the arguments of `call`, refusing one of a bundle this client does not bind."""
        if self._binding != call.binding:
            raise EncodeError("the connection does not bind the bundle of the call at its version")
        return call.encoded()

    def start[R](
        self, call: Call[R], *, cancelled: bool = False, **options: Unpack[CallOptions]
    ) -> Pending[Returned[R]]:
        """
        Send `call`, which the `of` of a generated function returns, with Cancel in the same write
        when `cancelled`.
        """
        body = write_call(call.ordinal, self._args(call), self._credit, options)
        return self._start(Sent.CALL, body, Returning(call.result), cancelled=cancelled)

    def run[R](self, call: Call[R], **options: Unpack[CallOptions]) -> Returned[R]:
        """Make `call` and wait for what it returns."""
        return self.start(call, **options).result()

    def request[R](
        self, numbers: Numbers, call: Call[R], **options: Unpack[CallOptions]
    ) -> Request[Returned[R]]:
        """Returns what `start` sends, under the next of `numbers`."""
        args = self._args(call)
        return self._numbered(
            numbers,
            Sent.CALL,
            lambda _: Returning(call.result),
            lambda n: write_call(call.ordinal, args, self._credit, options, n),
        )

    def start_call(
        self,
        ordinal: int,
        args: bytes,
        result: Type,
        *,
        cancelled: bool = False,
        **options: Unpack[CallOptions],
    ) -> Pending[CallReply]:
        """
        Send Call of `ordinal` of the bound bundle, `args` its arguments' encodings concatenated and
        `result` the type its descriptor gives, with Cancel in the same write when `cancelled`.
        """
        body = write_call(ordinal, args, self._credit, options)
        return self._start(
            Sent.CALL, body, called(self.edition.codec, result), cancelled=cancelled
        )

    def call(
        self, ordinal: int, args: bytes, result: Type, **options: Unpack[CallOptions]
    ) -> CallReply:
        """Make the Call `start_call` sends and wait for its reply."""
        return self.start_call(ordinal, args, result, **options).result()

    def start_text(
        self,
        text: str,
        params: Sequence[Param] = (),
        *,
        cancelled: bool = False,
        **options: Unpack[TextOptions],
    ) -> Pending[TextReply]:
        """Send ad hoc `text`, with Cancel in the same write when `cancelled`."""
        codec = self.edition.codec
        body = write_text(text, params, codec, self._credit, options)
        return self._start(Sent.CALL_TEXT, body, Answered(codec), cancelled=cancelled)

    def text(
        self, text: str, params: Sequence[Param] = (), **options: Unpack[TextOptions]
    ) -> TextReply:
        """Run ad hoc `text` and wait for its reply."""
        return self.start_text(text, params, **options).result()

    def begin(self, **options: Unpack[BeginOptions]) -> int:
        """Begin an interactive transaction. Returns its id."""
        return self._start(Sent.BEGIN, write_begin(options), Opened()).result()

    def commit(self, txn: int, *, durability: Durability | None = None) -> End:
        return self._start(
            Sent.COMMIT, write_commit(txn, durability), Ended(commits=True)
        ).result()

    def rollback(self, txn: int) -> End:
        body = written(lambda w: w.unsigned(txn, 8))
        return self._start(Sent.ROLLBACK, body, Ended(commits=False)).result()

    def call_request(
        self,
        numbers: Numbers,
        ordinal: int,
        args: bytes,
        result: Type,
        **options: Unpack[CallOptions],
    ) -> Request[CallReply]:
        """Returns the Call `start_call` sends, under the next of `numbers`."""
        return self._numbered(
            numbers,
            Sent.CALL,
            lambda codec: called(codec, result),
            lambda n: write_call(ordinal, args, self._credit, options, n),
        )

    def text_request(
        self,
        numbers: Numbers,
        text: str,
        params: Sequence[Param] = (),
        **options: Unpack[TextOptions],
    ) -> Request[TextReply]:
        """Returns the CallText `start_text` sends, under the next of `numbers`."""
        codec = self.edition.codec
        return self._numbered(
            numbers,
            Sent.CALL_TEXT,
            Answered,
            lambda n: write_text(text, params, codec, self._credit, options, n),
        )

    def commit_request(
        self, numbers: Numbers, txn: int, *, durability: Durability | None = None
    ) -> Request[End]:
        """Returns Commit of `txn` under the next of `numbers`."""
        return self._numbered(
            numbers,
            Sent.COMMIT,
            lambda _: Ended(commits=True),
            lambda n: write_commit(txn, durability, n),
        )

    def _numbered[T](
        self,
        numbers: Numbers,
        kind: Sent,
        collector: Callable[[Codec], Collector[T]],
        body: Callable[[int], bytes],
    ) -> Request[T]:
        if self._client_id == _NO_CLIENT:
            raise EncodeError("a request number needs a client id")
        number = numbers.draw()
        return Request(number, self._client_id, kind, body(number), collector)

    def send[T](self, request: Request[T]) -> T:
        """
        Send `request` and wait for its reply. Send it again, on a new connection of the same client
        id once this one has ended, while it raises an AdtbError that is `unsettled`.
        """
        kind, body, collector = request.sending(self._client_id)
        return self._start(kind, body, collector(self.edition.codec)).result()

    def transact[T](
        self,
        run: Callable[[int], T],
        *,
        attempts: int,
        numbers: Numbers | None = None,
        **begin: Unpack[BeginOptions],
    ) -> Committed[T]:
        """
        Call `run` with the id of a new interactive transaction and commit it. Do so again in a
        fresh transaction while a call of it or its Commit fails with `Retry { Serialization }`, at
        most `attempts` times in all. Any other exception of `run` rolls the transaction back and is
        raised. With `numbers`, a Commit whose outcome is unknown raises an UnsettledError, and after
        any other exception nothing was committed.

        Preconditions: `run` has no effect outside the database.
        """
        integer(attempts, 1, (1 << 63) - 1, "attempts")
        for attempt in range(1, attempts + 1):
            txn = self.begin(**begin)
            try:
                value = run(txn)
            except BaseException as e:
                if _again(e) and attempt < attempts:
                    continue
                self._abandon(txn)
                raise
            request = self.commit_request(numbers, txn) if numbers is not None else None
            try:
                end = self.send(request) if request is not None else self.commit(txn)
                return Committed(value, end, attempt)
            except AdtbError as e:
                if _again(e) and attempt < attempts:
                    continue
                if request is not None and e.unsettled:
                    raise UnsettledError(request) from e
                raise
        raise AssertionError("the last attempt returns or raises")

    def _abandon(self, txn: int) -> None:
        """Roll `txn` back. One that cannot be is aborted by the server at its time limit."""
        try:
            self.rollback(txn)
        except AdtbError:
            pass

    def ping(self) -> None:
        """Send Ping and wait for its Pong."""
        self._answered(Protocol.ping)

    def goodbye(self) -> None:
        """Send Goodbye and wait for the server to close the connection."""
        self._answered(Protocol.goodbye)

    def _answered(self, ask: Callable[[Protocol], Reply[None]]) -> None:
        reply = self._connection.act(ask)
        self._connection.wait(reply)
        reply.get()

    def close(self) -> None:
        """Close the connection without Goodbye, cancelling every call still running on it."""
        self._connection.push(lambda protocol: protocol.end(_closed()))


def _again(error: BaseException) -> bool:
    return isinstance(error, ServerError) and error.is_serialization
