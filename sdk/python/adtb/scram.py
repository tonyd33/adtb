import base64
import binascii
import hashlib
import hmac
import re
import secrets
import unicodedata

from .errors import ConnectError
from .wire import utf8

_ITERATIONS = range(4096, 1_000_001)
_CHALLENGE = re.compile(
    r"r=([\x21-\x2b\x2d-\x7e]+),s=([^,]*),i=([1-9][0-9]{0,9})(?:,.*)?", re.DOTALL
)


def _refused(why: str) -> ConnectError:
    return ConnectError("scram", why)


def _base64(data: bytes) -> str:
    return base64.b64encode(data).decode()


def _unbase64(text: str) -> bytes:
    data = None
    try:
        data = base64.b64decode(text)
    except (binascii.Error, ValueError):
        pass
    if data is None or _base64(data) != text:
        raise _refused("the server sent no canonical base64")
    return data


def _hmac(key: bytes, data: str) -> bytes:
    return hmac.digest(key, data.encode(), "sha256")


def prove(password: str, salt: bytes, iterations: int, auth: str) -> tuple[bytes, bytes]:
    """
    Returns the client proof and the server signature of `password`, normalized to NFKC, over the
    exchange's AuthMessage `auth`.
    """
    secret = unicodedata.normalize("NFKC", password).encode()
    salted = hashlib.pbkdf2_hmac("sha256", secret, salt, iterations)
    key = _hmac(salted, "Client Key")
    signature = _hmac(hashlib.sha256(key).digest(), auth)
    proof = bytes(a ^ b for a, b in zip(key, signature, strict=True))
    return proof, _hmac(_hmac(salted, "Server Key"), auth)


class Scram:
    """The client's side of one SCRAM-SHA-256 exchange, which binds `channel` when given it."""

    def __init__(self, password: str, channel: bytes | None, nonce: bytes | None = None) -> None:
        self._password = password
        self._header = "n,," if channel is None else "p=tls-server-end-point,,"
        self._bound = _base64(self._header.encode() + (channel or b""))
        self._nonce = _base64(nonce or secrets.token_bytes(18))
        self._signature: bytes | None = None

    @property
    def mechanism(self) -> str:
        return "SCRAM-SHA-256" if self._header == "n,," else "SCRAM-SHA-256-PLUS"

    @property
    def _bare(self) -> str:
        return f"n=,r={self._nonce}"

    def first(self) -> bytes:
        return (self._header + self._bare).encode()

    def last(self, challenge: bytes) -> bytes:
        """Returns the client-final message answering the server-first message `challenge`."""
        text = utf8(challenge)
        parts = _CHALLENGE.fullmatch(text)
        if self._signature is not None or parts is None:
            raise _refused("the server's challenge is a second one or malformed")
        nonce, salt, count = parts.groups()
        if not nonce.startswith(self._nonce) or nonce == self._nonce:
            raise _refused("the server's nonce does not extend the client's")
        if int(count) not in _ITERATIONS:
            raise _refused("the server asks for too few or too many iterations")
        without = f"c={self._bound},r={nonce}"
        auth = f"{self._bare},{text},{without}"
        proof, self._signature = prove(self._password, _unbase64(salt), int(count), auth)
        return f"{without},p={_base64(proof)}".encode()

    def verify(self, last: bytes) -> None:
        """Check the server-final message `last`, which proves the server holds the verifier."""
        text = utf8(last)
        got = _unbase64(text[2:]) if text.startswith("v=") else b""
        if self._signature is None or not hmac.compare_digest(got, self._signature):
            raise _refused("the server does not prove it holds the role's verifier")
