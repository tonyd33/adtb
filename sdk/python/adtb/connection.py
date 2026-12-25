import errno
import os
import selectors
import socket
import ssl
import threading
from collections.abc import Callable
from contextlib import nullcontext
from dataclasses import dataclass
from functools import partial
from os import PathLike
from time import monotonic
from typing import Any

from .errors import AdtbError, ConnectError, ConnectionLostError, code_of
from .protocol import Protocol, Reply

_ALPN = "adt"
_CHUNK = 65536


@dataclass(frozen=True, slots=True)
class Tls:
    """
    `ca` is the PEM file of the authorities trusted to issue the server's certificate and `name`
    the DNS name or IP address the certificate is for, the host by default. `certificate` and `key`
    are the PEM files of the chain and the unencrypted key the `Certificate` mechanism presents.
    """

    ca: str | PathLike[str]
    name: str | None = None
    certificate: str | PathLike[str] | None = None
    key: str | PathLike[str] | None = None


@dataclass(frozen=True, slots=True)
class Unix:
    path: str | PathLike[str]


@dataclass(frozen=True, slots=True)
class Tcp:
    host: str
    port: int
    tls: Tls


type Address = Unix | Tcp


def _no_passphrase() -> str:
    raise ConnectError("options", "the client's key is encrypted")


def _tls_context(tls: Tls) -> ssl.SSLContext:
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.minimum_version = ssl.TLSVersion.TLSv1_3
    context.set_alpn_protocols([_ALPN])
    try:
        context.load_verify_locations(cafile=tls.ca)
        if tls.certificate is not None:
            context.load_cert_chain(tls.certificate, tls.key, password=_no_passphrase)
        return context
    except OSError as e:
        why = f"a file of the tls does not read: {code_of(e)}"
    raise ConnectError("options", why)


def _tcp(address: Tcp, left: Callable[[], float]) -> socket.socket:
    """Returns a socket connected to the first address of the host that takes a connection."""
    failed: OSError | None = None
    for family, kind, proto, _, at in socket.getaddrinfo(
        address.host, address.port, type=socket.SOCK_STREAM
    ):
        sock = socket.socket(family, kind, proto)
        try:
            sock.settimeout(left())
            sock.connect(at)
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            return sock
        except OSError as e:
            sock.close()
            failed = e
        except BaseException:
            sock.close()
            raise
    raise failed or OSError(errno.EADDRNOTAVAIL, "")


def _dialled(address: Address, left: Callable[[], float]) -> socket.socket:
    if isinstance(address, Unix):
        path = os.fsencode(address.path)
        if b"\0" in path:
            # The kernel would connect to the path before it.
            raise ConnectError("options", "the path of the address holds a null byte")
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            sock.settimeout(left())
            sock.connect(path)
        except BaseException:
            sock.close()
            raise
        return sock
    context = _tls_context(address.tls)
    plain = _tcp(address, left)
    try:
        plain.settimeout(left())
        name = address.host if address.tls.name is None else address.tls.name
        secure = context.wrap_socket(plain, server_hostname=name)
    except BaseException:
        plain.close()
        raise
    if secure.selected_alpn_protocol() != _ALPN:
        secure.close()
        raise ConnectError("transport", f"the server does not serve the protocol {_ALPN}")
    return secure


def dial(address: Address, timeout: float) -> socket.socket:
    """Returns a socket connected to `address`, its TLS handshake complete within `timeout` s."""
    if not isinstance(address, Unix | Tcp):
        raise ConnectError("options", "the address is neither a Unix nor a Tcp")
    if isinstance(address, Tcp) and address.tls is None:
        raise ConnectError("plaintext", "a TCP connection needs TLS")
    if isinstance(address, Tcp) and not isinstance(address.tls, Tls):
        raise ConnectError("options", "the tls of the address is no Tls")
    until = monotonic() + timeout

    def left() -> float:
        if (seconds := until - monotonic()) <= 0:
            raise TimeoutError
        return seconds

    try:
        return _dialled(address, left)
    except ConnectError as e:
        why = e
    except TimeoutError:
        why = ConnectError("timeout", "no connection was made in time")
    except OSError as e:
        why = ConnectError("transport", f"the connection fails: {code_of(e)}")
    except (ValueError, TypeError, OverflowError) as e:
        why = ConnectError("options", f"the address or its TLS is refused: {code_of(e)}")
    # Raised out of the handler: the error it caught, which would be its context, can quote the
    # address.
    raise why.with_traceback(None)


def certificate_of(sock: socket.socket) -> bytes:
    """Returns the DER of the server's certificate, empty when `sock` has none."""
    held = sock.getpeercert(binary_form=True) if isinstance(sock, ssl.SSLSocket) else None
    return held or b""


class Connection:
    """
    Carries `protocol` over `sock`, within the calls of its threads: it starts none of its own, and
    reads while a thread waits. One thread at a time moves the bytes of all.

    An interrupt leaves none of its locks held: each is a lock of `threading` that a `with` takes,
    which Python interrupts only before it is taken or after it is let go. What tells that a thread
    polls is such a lock too.
    """

    def __init__(self, sock: socket.socket, protocol: Protocol, timeout: float) -> None:
        self._sock = sock
        self._protocol = protocol
        self._timeout = timeout
        self._since = monotonic()
        # Guards every field below, the protocol and the socket. `_alone` takes it.
        self._lock = threading.Lock()
        # Held while a thread waits for the lock, so that one that takes it again at once goes
        # behind.
        self._door = threading.Lock()
        # Held by the thread that polled last until its poll ends. Any other sleeps until then.
        self._gate = threading.Lock()
        # One object for each wait under way.
        self._waits: set[object] = set()
        sock.setblocking(False)
        self._wake, self._woken = socket.socketpair()
        self._wake.setblocking(False)
        self._woken.setblocking(False)
        self._selector = selectors.DefaultSelector()
        self._selector.register(sock, selectors.EVENT_READ)
        self._selector.register(self._woken, selectors.EVENT_READ)

    @property
    def ended(self) -> bool:
        return self._protocol.ended is not None

    def _alone[T](self, do: Callable[[], T], *, again: bool = False) -> T:
        """
        Do `do` while no other thread moves bytes or touches the protocol, after every thread that
        waits to when `again`. Close the socket once the connection ended.
        """
        if again:
            with self._door:
                pass
        with nullcontext() if again else self._door, self._lock:
            try:
                return do()
            finally:
                if self._protocol.ended is not None:
                    self._close()

    def act[T](self, do: Callable[[Protocol], T]) -> T:
        """
        Do `do` with the protocol brought up to date with what has arrived, then write what it is to
        send.
        """
        protocol = self._protocol

        def acted() -> T:
            while protocol.ended is None and self._step():
                if protocol.waited:
                    break
            made = self._guarded(partial(do, protocol))
            self._guarded(self._send)
            if protocol.outgoing:
                self._notice()
            return made

        made = self._alone(acted)
        if protocol.outgoing:
            self._until(lambda: not protocol.outgoing)
        return made

    def wait(self, reply: Reply[Any]) -> None:
        """Return once `reply` is done."""
        self._until(lambda: reply.done)

    def handshake(self) -> None:
        """Return once the server is Ready or the connection ended."""
        protocol = self._protocol
        self._until(lambda: protocol.ready is not None or protocol.ended is not None)

    def push(self, do: Callable[[Protocol], None]) -> None:
        """Do `do` and send what it is to send without waiting for the socket to take it."""

        def pushed() -> None:
            self._guarded(partial(do, self._protocol))
            self._guarded(self._send)
            self._notice()

        self._alone(pushed)

    def _close(self) -> None:
        """Close the socket, or wake the thread that polls it, which then does."""
        if self._gate.locked():
            self._notice()
            return
        self._selector.close()
        for sock in (self._sock, self._wake, self._woken):
            sock.close()

    def _notice(self) -> None:
        """Wake the thread that polls, if one does, to look at what has changed."""
        # A thread that slept until a poll ended holds the gate a moment, the socket closed or not.
        if self._gate.locked() and self._wake.fileno() != -1:
            try:
                self._wake.send(b"\0")
            except BlockingIOError:
                pass

    def _until(self, done: Callable[[], bool]) -> None:
        """Move bytes, or sleep while another thread polls, until `done`."""
        wait = object()
        again = False
        try:
            while True:
                gate = threading.Lock()
                with gate:
                    turn = self._alone(partial(self._turn, wait, gate, done), again=again)
                    if turn is None:
                        return
                    at, left = turn
                    if at is gate:
                        self._selector.select(left)
                        again = left == 0
                        continue
                with at:
                    again = False
        finally:
            self._waits.discard(wait)
            if self._protocol.ended is not None:
                # The thread that ended it left the socket open if this one was polling.
                self._alone(lambda: None)

    def _turn(
        self, wait: object, gate: threading.Lock, done: Callable[[], bool]
    ) -> tuple[threading.Lock, float] | None:
        """
        Move the bytes the socket takes and has now for `wait`. Returns None once `done`, `gate` and
        for how long to poll while holding it, or the gate of the thread that polls.
        """
        if done():
            return None
        if not self._waits:
            self._since = monotonic()
        self._waits.add(wait)
        if self._gate.locked():
            return self._gate, 0
        try:
            self._woken.recv(_CHUNK)
        except BlockingIOError:
            pass
        moved = self._step()
        if done():
            return None
        left = 0.0 if moved else self._since + self._timeout - monotonic()
        if not moved and left <= 0:
            lost = ConnectionLostError("timeout", "the server was silent for too long")
            self._guarded(partial(self._protocol.end, lost))
            return None
        writes = selectors.EVENT_WRITE if self._protocol.outgoing else 0
        self._selector.modify(self._sock, selectors.EVENT_READ | writes)
        self._gate = gate
        return gate, left

    def _step(self) -> bool:
        """Send and receive what the socket takes and has now. Returns whether a byte moved."""
        moved = self._guarded(self._moved)
        if moved:
            self._notice()
        return moved

    def _guarded[T](self, do: Callable[[], T]) -> T:
        """
        Do `do`. End the connection on an exception, such as a KeyboardInterrupt, that may leave a
        byte moved and unaccounted for or the protocol half changed. An AdtbError is a refusal,
        which changes nothing.
        """
        try:
            return do()
        except AdtbError:
            raise
        except BaseException:
            why = "the client was interrupted while it moved a message"
            self._protocol.end(ConnectionLostError("closed", why))
            raise

    def _moved(self) -> bool:
        moved = self._send()
        data = None
        try:
            data = self._sock.recv(_CHUNK)
        except (BlockingIOError, ssl.SSLWantReadError, ssl.SSLWantWriteError):
            pass
        except OSError as e:
            why = f"the connection fails: {code_of(e)}"
            self._protocol.end(ConnectionLostError("transport", why))
        if data == b"":
            why = "the server closed the connection"
            self._protocol.end(ConnectionLostError("closed", why))
        elif data:
            self._since = monotonic()
            self._protocol.receive(data)
            self._send()
            moved = True
        return moved

    def _send(self) -> bool:
        outgoing = self._protocol.outgoing
        moved = False
        while outgoing:
            try:
                sent = self._sock.send(bytes(outgoing[:_CHUNK]))
            except (BlockingIOError, ssl.SSLWantReadError, ssl.SSLWantWriteError):
                break
            except OSError:
                # What the server sent before it closed is still to be read, and says why it did.
                outgoing.clear()
                break
            del outgoing[:sent]
            moved = True
        return moved


def as_connect_error(error: AdtbError) -> AdtbError:
    """Returns `error`, which ended a handshake, as what `connect` raises."""
    if isinstance(error, ConnectionLostError):
        return ConnectError(error.reason, str(error))
    return error
