import struct
from dataclasses import dataclass

from .errors import MalformedError
from .messages import HANDSHAKE_FRAME, Got, Sent, read_end

_HEADER = struct.Struct("<IIBBH")
_MORE = 1
_LARGEST_SENT = 65536

MOST_BUFFERED = 1 << 26
"""The most bytes the messages of one connection hold before they are whole."""

_KINDS = {int(kind): kind for kind in Got}
_CONTROL = frozenset({Got.AUTH_CHALLENGE, Got.READY, Got.PONG, Got.PUSH})
"""The kinds sent on stream 0 alone. An Error is sent on any stream, every other on a request's."""


@dataclass(frozen=True, slots=True)
class Frame:
    stream: int
    kind: Got
    body: bytes
    more: bool = False
    """Whether another frame of its message follows."""


def framed(stream: int, kind: Sent, body: bytes, most: int) -> bytes:
    """Returns the frames of the message `body` of `kind` on `stream`, each within `most` bytes."""
    size = min(most, _LARGEST_SENT)
    out = bytearray()
    for at in range(0, max(len(body), 1), size):
        part = body[at : at + size]
        more = _MORE if at + size < len(body) else 0
        out += _HEADER.pack(len(part), stream, kind, more, 0)
        out += part
    return bytes(out)


class Frames:
    """Cuts the server's bytes into frames."""

    def __init__(self) -> None:
        self.most = HANDSHAKE_FRAME
        """The largest frame body it accepts."""
        self._input = bytearray()
        self._header: tuple[int, int, Got, bool] | None = None

    @property
    def empty(self) -> bool:
        """Whether it holds no byte past the frames it returned."""
        return not self._input and self._header is None

    def feed(self, data: bytes) -> None:
        self._input += data

    def _take(self, size: int) -> bytes | None:
        if len(self._input) < size:
            return None
        taken = bytes(self._input[:size])
        del self._input[:size]
        return taken

    def next(self) -> Frame | None:
        """Returns the next whole frame, checking its header before its body is awaited."""
        if self._header is None:
            head = self._take(_HEADER.size)
            if head is None:
                return None
            self._header = self._checked(head)
        length, stream, kind, more = self._header
        body = self._take(length)
        if body is None:
            return None
        self._header = None
        return Frame(stream, kind, body, more)

    def _checked(self, head: bytes) -> tuple[int, int, Got, bool]:
        length, stream, code, flags, reserved = _HEADER.unpack(head)
        if length > self.most:
            raise MalformedError("a frame is larger than the client accepts")
        if flags & ~_MORE or reserved:
            raise MalformedError("a frame has an unknown flag or a reserved field that is not 0")
        kind = _KINDS.get(code)
        if kind is None:
            raise MalformedError("the server sent a kind it never sends this client")
        if kind != Got.ERROR and (kind in _CONTROL) != (stream == 0):
            raise MalformedError(f"the server sent {kind.name} on a stream that never holds it")
        return length, stream, kind, flags != 0


@dataclass(slots=True)
class _Partial:
    kind: Got
    joined: bytearray
    cut: bool
    """Whether it ends its stream in place of the rest of another message."""


class Messages:
    """Joins the frames of each stream into messages."""

    def __init__(self, most: int = MOST_BUFFERED) -> None:
        self._most = most
        self._partial: dict[int, _Partial] = {}
        self._held = 0

    def join(self, frame: Frame) -> bytes | None:
        """
        Returns the body of the message `frame` completes. An Error, and an End that states
        `incomplete`, end a stream whose message is unfinished and discard that message.
        """
        begun = self._partial.pop(frame.stream, None)
        if begun is None:
            begun = _Partial(frame.kind, bytearray(), cut=False)
        elif begun.kind != frame.kind:
            if frame.kind not in (Got.ERROR, Got.END):
                raise MalformedError("a message changes its kind")
            self._held -= len(begun.joined)
            begun = _Partial(frame.kind, bytearray(), cut=True)
        if self._held + len(frame.body) > self._most:
            raise MalformedError("the unfinished messages hold more bytes than the client accepts")
        if frame.more:
            begun.joined += frame.body
            self._held += len(frame.body)
            self._partial[frame.stream] = begun
            return None
        self._held -= len(begun.joined)
        body = bytes(begun.joined + frame.body) if begun.joined else frame.body
        if begun.cut and frame.kind == Got.END and not read_end(body).incomplete:
            raise MalformedError("an End leaves a message unfinished")
        return body
