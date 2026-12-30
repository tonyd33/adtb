"""A server of one process that answers each frame of a client as a test says."""

import base64
import hashlib
import hmac
import re
import shutil
import socket
import struct
import tempfile
import threading
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Self

import adtb
from adtb.messages import Got, Sent

PATIENCE = 20.0
"""How long a test waits for what is to come, in seconds."""

END_OF_ONE_ATTEMPT = bytes.fromhex("01 01 07 00 00 00 00 00 00 00 09 00 00 00 00 00 00 00 05 00 00 00 00 00 00 00 00 00")


@dataclass(frozen=True)
class Asked:
    """A frame the client sent."""

    kind: int
    stream: int
    body: bytes


def frame(kind: Got, stream: int, body: bytes, *, more: bool = False) -> bytes:
    return struct.pack("<IIBBH", len(body), stream, kind, int(more), 0) + body


def ready(edition: str = "2026-10", final: bytes = b"") -> bytes:
    """Returns the body of a Ready of protocol 2.0 with no features, codec or limits."""
    return b"".join(
        [
            bytes.fromhex("0200 0000 00 00 00400000 08000000 0100000000000000 04 66616b65"),
            bytes([len(edition)]) + edition.encode(),
            bytes([len(final)]) + final,
            bytes.fromhex("00 80c3c90100000000 00 00 00"),
        ]
    )


def end(rows: int) -> bytes:
    """Returns the body of an End of `rows` rows, one attempt and the commit position 7/9."""
    return rows.to_bytes(8, "little") + END_OF_ONE_ATTEMPT


END = end(0)
TXN = (42).to_bytes(8, "little")
GREETING = frame(Got.READY, 0, ready())


def _nonce(hello: Asked) -> str:
    found = re.search(rb"n,,n=,r=([A-Za-z0-9+/]{24})", hello.body)
    assert found, "a Hello with a SCRAM client-first message"
    return found[1].decode()


def _server_first(hello: Asked) -> str:
    return f"r={_nonce(hello)}more,s=AAAA,i=4096"


def challenge(hello: Asked) -> bytes:
    """Returns the frame of a challenge of 4096 rounds that extends the nonce of `hello`."""
    first = _server_first(hello).encode()
    return frame(Got.AUTH_CHALLENGE, 0, bytes([len(first)]) + first)


def proof(password: str, hello: Asked) -> bytes:
    """Returns the server-final message that proves the verifier of `password`."""
    nonce = _nonce(hello)
    auth = f"n=,r={nonce},{_server_first(hello)},c=biws,r={nonce}more"
    salted = hashlib.pbkdf2_hmac("sha256", password.encode(), bytes(3), 4096)
    key = hmac.digest(salted, b"Server Key", "sha256")
    return b"v=" + base64.b64encode(hmac.digest(key, auth.encode(), "sha256"))


type Answer = Callable[[Asked], bytes | None]


class Fake:
    """
    Answers the Hello of each connection with `hello` and each frame after it with what `answer`
    returns, closing the connection for None. `asked` holds every frame its clients sent.
    """

    def __init__(self, answer: Answer = lambda _: b"", hello: bytes | Answer = GREETING) -> None:
        self.asked: list[Asked] = []
        self.closed = threading.Event()
        """Set once a client closed a connection."""
        self._answer = answer
        self._hello: Answer = hello if callable(hello) else lambda _: hello
        self._failed: list[BaseException] = []
        self._clients: list[adtb.Client] = []
        self._sockets: list[socket.socket] = []
        self._directory = Path(tempfile.mkdtemp(prefix="adtb-py-"))
        self.path = self._directory / "s"
        self._listener = socket.socket(socket.AF_UNIX)
        self._listener.bind(str(self.path))
        self._listener.listen()
        self._threads = [threading.Thread(target=self._listen)]
        self._threads[0].start()

    def connect(self, **options: Any) -> adtb.Client:
        given = {"role": "web", "auth": adtb.Peer(), "timeout": PATIENCE, **options}
        self._clients.append(adtb.connect(adtb.Unix(self.path), **given))
        return self._clients[-1]

    def kinds(self, *but: Sent) -> list[Sent]:
        return [Sent(a.kind) for a in self.asked if a.kind not in but]

    def _listen(self) -> None:
        while True:
            try:
                sock, _ = self._listener.accept()
            except OSError:
                return
            self._sockets.append(sock)
            self._threads.append(threading.Thread(target=self._serve, args=(sock,)))
            self._threads[-1].start()

    def _serve(self, sock: socket.socket) -> None:
        try:
            with sock, sock.makefile("rb") as stream:
                answer = self._hello
                if stream.read(4) != b"adt\0":
                    return
                while head := stream.read(12):
                    size, on, kind = struct.unpack("<IIB3x", head)
                    self.asked.append(Asked(kind, on, stream.read(size)))
                    reply = answer(self.asked[-1])
                    answer = self._answer
                    if reply is None:
                        return
                    sock.sendall(reply)
                self.closed.set()
        except (ConnectionError, struct.error):
            self.closed.set()
        except OSError:
            pass
        except BaseException as e:
            self._failed.append(e)

    def __enter__(self) -> Self:
        return self

    def __exit__(self, *_: object) -> None:
        for client in self._clients:
            client.close()
        self._listener.shutdown(socket.SHUT_RDWR)
        self._threads[0].join(PATIENCE)
        for sock in self._sockets:
            try:
                sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
        for thread in self._threads:
            thread.join(PATIENCE)
            assert not thread.is_alive(), "every thread of the server ends"
        self._listener.close()
        shutil.rmtree(self._directory)
        if self._failed:
            raise self._failed[0]
