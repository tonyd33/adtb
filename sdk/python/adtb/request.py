import threading
from abc import ABC, abstractmethod
from collections.abc import Callable
from dataclasses import dataclass
from typing import override

from .errors import AdtbError, EncodeError, MalformedError
from .messages import End, Got, Sent, read_end, read_txn
from .value import Codec, Value
from .wire import Reader, integer, whole
from .wiretype import SetType, Type, read_type


class Collector[T](ABC):
    """Takes the messages of a stream but Error in turn."""

    takes: frozenset[Got]
    """The kinds that may come next."""

    @abstractmethod
    def take(self, kind: Got, body: bytes) -> T | AdtbError | None:
        """
        Take a message of a kind that may come. Returns the reply, or the error that is raised in
        place of one, once a message completes it.
        """


def _rows(read: Callable[[Reader], Value], body: bytes) -> list[Value]:
    return whole(body, lambda r: [read(r) for _ in range(r.count())])


def _end(body: bytes, rows: int) -> End:
    """Returns the End `body` holds, refusing one that does not count the `rows` that came."""
    end = read_end(body)
    if end.rows != rows:
        raise MalformedError("an End does not count the rows that came")
    return end


@dataclass(frozen=True, slots=True)
class CallReply:
    """The reply to a Call: each element of its result, one for a result that is no set."""

    rows: list[Value]
    end: End


class Called(Collector[CallReply]):
    """
    Collects a Call's reply, whose elements `read` reads. It refuses a result that is no `set` and
    yet no one element, unless the End says that it is incomplete.
    """

    takes = frozenset({Got.ROWS, Got.END})

    def __init__(self, read: Callable[[Reader], Value], set: bool) -> None:
        self._one = not set
        self._read = read
        self._rows: list[Value] = []

    @override
    def take(self, kind: Got, body: bytes) -> CallReply | None:
        if kind == Got.ROWS:
            self._rows += _rows(self._read, body)
            return None
        end = _end(body, len(self._rows))
        if self._one and len(self._rows) != 1 and not end.incomplete:
            raise MalformedError("a result that is no set has another number of elements than 1")
        return CallReply(self._rows, end)


def called(codec: Codec, result: Type) -> Called:
    """Returns what collects a Call's reply, `result` the type its signature gives."""
    set = isinstance(result, SetType)
    return Called(codec.reader(result.element if isinstance(result, SetType) else result), set)


@dataclass(frozen=True, slots=True)
class TextResult:
    """
    The result of one item of ad hoc text: the type of each row, whether the rows come in the order
    of an `order by`, and the rows.
    """

    type: Type
    ordered: bool
    rows: list[Value]


@dataclass(frozen=True, slots=True)
class TextReply:
    results: list[TextResult]
    end: End


class Answered(Collector[TextReply]):
    """Collects a CallText's reply."""

    takes = frozenset({Got.RESULT_TYPE, Got.END})

    def __init__(self, codec: Codec) -> None:
        self._codec = codec
        self._results: list[TextResult] = []
        self._read: Callable[[Reader], Value] | None = None

    @override
    def take(self, kind: Got, body: bytes) -> TextReply | None:
        if kind == Got.END:
            return TextReply(self._results, _end(body, sum(len(r.rows) for r in self._results)))
        if kind == Got.ROWS and self._read is not None:
            self._results[-1].rows.extend(_rows(self._read, body))
            return None
        type, ordered = whole(body, lambda r: (read_type(r), r.flag("the ordered flag")))
        self._read = self._codec.reader(type)
        self._results.append(TextResult(type, ordered, []))
        self.takes = frozenset({Got.RESULT_TYPE, Got.ROWS, Got.END})
        return None


class Opened(Collector[int]):
    """Collects the transaction id that answers a Begin."""

    takes = frozenset({Got.TXN_OPENED})

    @override
    def take(self, kind: Got, body: bytes) -> int:
        return read_txn(body)


class Ended(Collector[End]):
    """Collects the End that answers a Rollback, or a Commit, whose End carries its position."""

    takes = frozenset({Got.END})

    def __init__(self, *, commits: bool) -> None:
        self._commits = commits

    @override
    def take(self, kind: Got, body: bytes) -> End:
        end = _end(body, 0)
        if self._commits and end.commit is None:
            raise MalformedError("the End of a Commit carries no commit position")
        return end


class Numbers:
    """
    The request numbers of one client id above `last`, each drawn once, from any thread.

    Preconditions: `last` is at least every number sent before with the client id.
    """

    def __init__(self, last: int) -> None:
        self._last = integer(last, 0, (1 << 64) - 1, "the last request number")
        self._lock = threading.Lock()

    def draw(self) -> int:
        with self._lock:
            if self._last == (1 << 64) - 1:
                raise EncodeError("every request number is drawn")
            self._last += 1
            return self._last


@dataclass(frozen=True, slots=True)
class Request[T]:
    """
    A write carrying the request number `number`: a Call or CallText outside an interactive
    transaction, or a Commit. Every send of it carries the same number and body.
    """

    number: int
    _client_id: bytes
    _kind: Sent
    _body: bytes
    _collector: Callable[[Codec], Collector[T]]

    def sending(self, client_id: bytes) -> tuple[Sent, bytes, Callable[[Codec], Collector[T]]]:
        """Returns what a client whose id is `client_id` sends, refusing one of another id."""
        if self._client_id != client_id:
            raise EncodeError("a request is sent again under the client id that made it")
        return self._kind, self._body, self._collector
