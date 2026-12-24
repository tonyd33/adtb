"""The state of one connection's protocol. It does no I/O and reads no clock."""

import enum
import secrets
from collections import Counter, deque
from typing import Any, cast

from .edition import Edition
from .errors import (
    AdtbError,
    ConnectError,
    ConnectionLostError,
    MalformedError,
    UnwrittenError,
)
from .frames import Frame, Frames, Messages, framed
from .messages import HANDSHAKE_FRAME, Got, Ready, Sent, read_ready, read_refusal
from .request import Collector
from .scram import Scram
from .wire import Reader, whole, written

_PREFACE = b"adt\0"
_LAST_STREAM = 0xFFFF_FFFF


class Reply[T]:
    """The outcome of a request once it is `done`."""

    def __init__(self) -> None:
        self.done = False
        self._value: T | None = None
        self._error: AdtbError | None = None

    def settle(self, value: T) -> None:
        self._value, self.done = value, True

    def fail(self, error: AdtbError) -> None:
        self._error, self.done = error, True

    def get(self) -> T:
        """Returns the reply or raises why there is none, which is unknown until it is `done`."""
        if self._error is not None:
            raise self._error.with_traceback(None)
        if not self.done:
            raise ConnectionLostError("closed", "the reply has not come")
        return cast(T, self._value)


class _Phase(enum.Enum):
    GREETED = enum.auto()
    """The Hello waits for a challenge or Ready."""
    ANSWERED = enum.auto()
    """The answer to the challenge waits for Ready."""
    OPEN = enum.auto()


class Protocol:
    """
    What a client that sent the Hello `hello` sends and how it takes what the server sends. `hello`
    accepts frames of `accepted` bytes, asks for `edition` and begins the exchange `scram`, if any.

    Send the bytes of `outgoing`, deleting those sent, and pass what arrives to `receive`. The
    connection is open once `ready` is set and over once `ended` is: close the socket then.
    """

    def __init__(self, hello: bytes, accepted: int, edition: Edition, scram: Scram | None) -> None:
        self.outgoing = bytearray(_PREFACE)
        self.ready: Ready | None = None
        self.ended: AdtbError | None = None
        self.edition = edition
        self._accepted = accepted
        self._scram = scram
        self._phase = _Phase.GREETED
        self._largest_sent = HANDSHAKE_FRAME
        self._frames = Frames()
        self._messages = Messages()
        self._streams: dict[int, tuple[Collector[Any], Reply[Any]]] = {}
        self._pings: deque[tuple[int, Reply[None]]] = deque()
        self._goodbye: Reply[None] | None = None
        self._last = 0
        self._send(0, Sent.HELLO, hello)

    @property
    def waited(self) -> bool:
        """Whether something waits for the server."""
        return bool(self._streams or self._pings or self._goodbye or self.ready is None)

    def _send(self, stream: int, kind: Sent, body: bytes = b"") -> None:
        self.outgoing += framed(stream, kind, body, self._largest_sent)

    def _writable(self) -> None:
        if self.ended is not None:
            raise UnwrittenError("the connection has ended") from self.ended
        if self._goodbye is not None:
            raise UnwrittenError("the client said Goodbye")

    def request[T](
        self, kind: Sent, body: bytes, collector: Collector[T], *, cancelled: bool = False
    ) -> tuple[int, Reply[T]]:
        """
        Open a stream with a request, with Cancel right after it when `cancelled`. Returns the
        stream's id and the request's reply.
        """
        self._writable()
        if self._last == _LAST_STREAM:
            raise UnwrittenError("the connection has opened every stream it may")
        self._last += 1
        reply: Reply[T] = Reply()
        self._streams[self._last] = collector, reply
        self._send(self._last, kind, body)
        if cancelled:
            self._send(self._last, Sent.CANCEL)
        return self._last, reply

    def cancel(self, stream: int) -> None:
        """Send Cancel on `stream`, nothing once it has closed or after Goodbye."""
        if stream in self._streams and self._goodbye is None:
            self._send(stream, Sent.CANCEL)

    def ping(self) -> Reply[None]:
        self._writable()
        nonce = secrets.randbits(64)
        self._send(0, Sent.PING, written(lambda w: w.unsigned(nonce, 8)))
        reply: Reply[None] = Reply()
        self._pings.append((nonce, reply))
        return reply

    def goodbye(self) -> Reply[None]:
        """Send Goodbye. Its reply is the server closing the connection."""
        self._writable()
        self._send(0, Sent.GOODBYE)
        self._goodbye = Reply()
        return self._goodbye

    def end(self, error: AdtbError) -> None:
        """
        End the connection for `error`, which fails every request open. Only the first counts, and
        one an exception cut short is no first: the next does what it left.
        """
        if self.ended is not None:
            return
        if self._goodbye is not None and not self._goodbye.done:
            if isinstance(error, ConnectionLostError) and error.reason == "closed":
                self._goodbye.settle(None)
            else:
                self._goodbye.fail(error)
        for reply in [*(r for _, r in self._streams.values()), *(r for _, r in self._pings)]:
            if not reply.done:
                reply.fail(error)
        self._streams.clear()
        self._pings.clear()
        self.outgoing.clear()
        # Last, as it says that no reply is open.
        self.ended = error.with_traceback(None)

    def receive(self, data: bytes) -> None:
        """Take the bytes `data` of the server's. Bytes that break the protocol end it."""
        if self.ended is not None:
            return
        granted: Counter[int] = Counter()
        try:
            self._frames.feed(data)
            while self.ended is None and (frame := self._frames.next()) is not None:
                self._frame(frame, granted)
        except AdtbError as e:
            self.end(e)
        if self.ended is not None or self._goodbye is not None:
            return
        for stream, size in granted.items():
            if size and stream in self._streams:
                self._send(stream, Sent.CREDIT, size.to_bytes(4, "little"))

    def _takes(self, stream: int, kind: Got) -> bool:
        """Returns whether a frame of `kind` may come next on `stream`."""
        if stream:
            opened = self._streams.get(stream)
            return opened is not None and (kind == Got.ERROR or kind in opened[0].takes)
        if kind == Got.ERROR:
            return True
        match self._phase:
            case _Phase.GREETED:
                return kind == Got.READY or (kind == Got.AUTH_CHALLENGE and self._scram is not None)
            case _Phase.ANSWERED:
                return kind == Got.READY
            case _Phase.OPEN:
                return kind == Got.PUSH or (kind == Got.PONG and bool(self._pings))

    def _frame(self, frame: Frame, granted: Counter[int]) -> None:
        if not self._takes(frame.stream, frame.kind):
            raise MalformedError(f"the server sent {frame.kind.name} where none is due")
        if frame.kind in (Got.RESULT_TYPE, Got.ROWS):
            granted[frame.stream] += len(frame.body)
        body = self._messages.join(frame)
        if body is None:
            return
        if frame.stream:
            self._answer(frame.stream, frame.kind, body)
        elif self._phase == _Phase.OPEN:
            self._serve(frame.kind, body)
        else:
            self._shake(frame.kind, body)

    def _answer(self, stream: int, kind: Got, body: bytes) -> None:
        collector, reply = self._streams[stream]
        if kind == Got.ERROR:
            reply.fail(self.edition.failure(body))
        elif (whole := collector.take(kind, body)) is not None:
            if isinstance(whole, AdtbError):
                reply.fail(whole)
            else:
                reply.settle(whole)
        if reply.done:
            del self._streams[stream]

    def _serve(self, kind: Got, body: bytes) -> None:
        """Take a message on stream 0 once the server is Ready."""
        if kind == Got.ERROR:
            lost = ConnectionLostError("closed", "the server ended the connection with an Error")
            lost.__cause__ = self.edition.failure(body)
            self.end(lost)
        elif kind == Got.PUSH:
            self.edition.check_notice(body)
        else:
            nonce, reply = self._pings[0]
            if whole(body, lambda r: r.unsigned(8)) != nonce:
                raise MalformedError("the server answers a Ping with another nonce")
            # `end` fails the replies listed, so one leaves the list once it is done.
            reply.settle(None)
            self._pings.popleft()

    def _shake(self, kind: Got, body: bytes) -> None:
        """Take a message of the handshake."""
        if kind == Got.ERROR:
            raise read_refusal(body)
        if kind == Got.AUTH_CHALLENGE and self._scram is not None:
            if not self._frames.empty:
                raise MalformedError("the server goes on before the client answers its challenge")
            answer = self._scram.last(whole(body, Reader.blob))
            self._phase = _Phase.ANSWERED
            self._send(0, Sent.AUTH_RESPONSE, written(lambda w: w.blob(answer)))
            return
        ready, final = read_ready(body)
        if self._scram is not None:
            self._scram.verify(final)
        elif final:
            raise MalformedError("Ready proves what nothing asked for")
        if ready.edition != self.edition.name:
            raise ConnectError("edition", "the server serves another edition than was asked for")
        self.ready = ready
        self._phase = _Phase.OPEN
        self._frames.most = self._accepted
        self._largest_sent = ready.max_frame
