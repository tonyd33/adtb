import re
import unicodedata
from collections.abc import Callable, Iterable
from dataclasses import dataclass

from .errors import EncodeError, MalformedError

SURROGATE = re.compile("[\ud800-\udfff]")


@dataclass(frozen=True, slots=True)
class Position:
    """A commit position and the history of the database it is on."""

    epoch: int
    lsn: int
    history: int


@dataclass(frozen=True, slots=True)
class Version:
    """A schema or catalog version: its log position and the 32 bytes of its content hash."""

    position: int
    hash: bytes


def utf8(data: bytes) -> str:
    """Returns the text the UTF-8 `data` spells, whether or not it is in NFC."""
    try:
        return data.decode()
    except UnicodeDecodeError:
        pass
    # Raised out of the handler: the decoder's error, which would be its context, holds `data`.
    raise MalformedError("a text is not UTF-8")


class Reader:
    """Reads the protocol's primitives, raising a MalformedError where the bytes hold none."""

    __slots__ = ("_data", "at")

    def __init__(self, data: bytes) -> None:
        self._data = data
        self.at = 0

    @property
    def remaining(self) -> int:
        return len(self._data) - self.at

    def since(self, start: int) -> bytes:
        """Returns the bytes read from `start` on."""
        return self._data[start : self.at]

    def finish(self) -> None:
        if self.remaining:
            raise MalformedError("bytes are left over")

    def take(self, size: int) -> bytes:
        start = self.at
        if size > len(self._data) - start:
            raise MalformedError("more bytes are due than are left")
        self.at = start + size
        return self._data[start : self.at]

    def unsigned(self, size: int) -> int:
        return int.from_bytes(self.take(size), "little")

    def signed(self, size: int) -> int:
        return int.from_bytes(self.take(size), "little", signed=True)

    def uvarint(self) -> int:
        value = 0
        for i in range(10):
            byte = self.unsigned(1)
            if i == 9 and byte > 1:
                raise MalformedError("a uvarint is longer than 10 bytes or exceeds 64 bits")
            value |= (byte & 0x7F) << 7 * i
            if byte < 0x80:
                if i and not byte:
                    raise MalformedError("a uvarint is not in its shortest form")
                break
        return value

    def count(self) -> int:
        """
        Returns the count of a list. An element of no bytes is the one value of its type, so more
        elements than bytes left are refused, one aside.
        """
        n = self.uvarint()
        if n > max(self.remaining, 1):
            raise MalformedError("a list counts more elements than bytes are left")
        return n

    def blob(self) -> bytes:
        return self.take(self.uvarint())

    def text(self) -> str:
        text = utf8(self.blob())
        if not unicodedata.is_normalized("NFC", text):
            raise MalformedError("a text is not in NFC")
        return text

    def flag(self, what: str) -> bool:
        """Returns whether the next byte is 1, refusing any but 0 and 1."""
        byte = self.unsigned(1)
        if byte > 1:
            raise MalformedError(f"{what} is neither 0 nor 1")
        return byte == 1

    def optional[T](self, read: Callable[[], T]) -> T | None:
        return read() if self.flag("the tag of an option") else None

    def options(self, *known: int) -> dict[int, bytes]:
        """Returns the value of each option of an option list by key, refusing a key not `known`."""
        out: dict[int, bytes] = {}
        last = -1
        for _ in range(self.count()):
            key = self.uvarint()
            if key <= last:
                raise MalformedError("the options are not in increasing order")
            if key not in known:
                raise MalformedError("an option is unknown")
            last = key
            out[key] = self.blob()
        return out

    def position(self) -> Position:
        out = Position(self.unsigned(8), self.unsigned(8), self.unsigned(8))
        if max(out.epoch, out.lsn, out.history) >= 1 << 63:
            raise MalformedError("a position is out of range")
        return out


def whole[T](data: bytes, read: Callable[[Reader], T]) -> T:
    """Returns what `read` reads of the whole of `data`, refusing bytes it leaves."""
    r = Reader(data)
    value = read(r)
    r.finish()
    return value


def integer(n: object, low: int, high: int, what: str) -> int:
    """Returns `n`, refusing one that is no integer from `low` to `high`."""
    if not isinstance(n, int) or isinstance(n, bool) or not low <= n <= high:
        raise EncodeError(f"{what} is no integer from {low} to {high}")
    return n


class Writer:
    """Writes the protocol's primitives, raising an EncodeError for a value that is none."""

    __slots__ = ("data",)

    def __init__(self) -> None:
        self.data = bytearray()

    def raw(self, data: bytes) -> None:
        if not isinstance(data, bytes):
            raise EncodeError("the value is no bytes")
        self.data += data

    def unsigned(self, n: int, size: int) -> None:
        integer(n, 0, (1 << 8 * size) - 1, f"a u{8 * size}")
        self.data += n.to_bytes(size, "little")

    def signed(self, n: int, size: int) -> None:
        most = 1 << 8 * size - 1
        integer(n, -most, most - 1, f"an I{8 * size}")
        self.data += n.to_bytes(size, "little", signed=True)

    def uvarint(self, n: int) -> None:
        integer(n, 0, (1 << 64) - 1, "a uvarint")
        while n >= 0x80:
            self.data.append(n & 0x7F | 0x80)
            n >>= 7
        self.data.append(n)

    def blob(self, data: bytes) -> None:
        if not isinstance(data, bytes):
            raise EncodeError("the value is no bytes")
        self.uvarint(len(data))
        self.data += data

    def text(self, text: str) -> None:
        if not isinstance(text, str):
            raise EncodeError("a text is no str")
        if half := SURROGATE.search(text):
            raise EncodeError(f"a text holds a surrogate at offset {half.start()}")
        if not unicodedata.is_normalized("NFC", text):
            pairs = enumerate(zip(text, unicodedata.normalize("NFC", text), strict=False))
            at = next((i for i, (given, nfc) in pairs if given != nfc), len(text))
            raise EncodeError(f"a text is not in NFC at offset {at}")
        self.blob(text.encode())

    def optional[T](self, value: T | None, write: Callable[[T], None]) -> None:
        self.unsigned(int(value is not None), 1)
        if value is not None:
            write(value)

    def options(self, options: Iterable[tuple[int, bytes]]) -> None:
        """Append the option list of `options`, each a key and its value, by increasing key."""
        held = list(options)
        self.uvarint(len(held))
        for key, value in held:
            self.uvarint(key)
            self.blob(value)

    def position(self, position: Position) -> None:
        if not isinstance(position, Position):
            raise EncodeError("the value is no Position")
        self.unsigned(position.epoch, 8)
        self.unsigned(position.lsn, 8)
        self.unsigned(position.history, 8)

    def version(self, version: Version) -> None:
        if not isinstance(version, Version):
            raise EncodeError("the value is no Version")
        if not isinstance(version.hash, bytes) or len(version.hash) != 32:
            raise EncodeError("a version's hash is no 32 bytes")
        self.unsigned(version.position, 8)
        self.raw(version.hash)


def written(write: Callable[[Writer], None]) -> bytes:
    """Returns the bytes `write` writes."""
    w = Writer()
    write(w)
    return bytes(w.data)
