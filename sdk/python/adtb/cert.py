import hashlib

_SEQUENCE = 0x30
_OID = 0x06

_RSA = "2a864886f70d0101"
_ECDSA = "2a8648ce3d04"
_HASHES = {
    f"{_RSA}04": "sha256",
    f"{_RSA}05": "sha256",
    f"{_RSA}0b": "sha256",
    f"{_RSA}0c": "sha384",
    f"{_RSA}0d": "sha512",
    f"{_ECDSA}01": "sha256",
    f"{_ECDSA}0302": "sha256",
    f"{_ECDSA}0303": "sha384",
    f"{_ECDSA}0304": "sha512",
    "2b6570": "sha256",
}
"""The hash `tls-server-end-point` names for each signature algorithm, by its identifier's hex."""


def _element(der: bytes, tag: int) -> tuple[bytes, bytes] | None:
    """Returns the contents of the DER element of `tag` that `der` starts with, and what follows."""
    if len(der) < 2 or der[0] != tag:
        return None
    length, start = der[1], 2
    if length >= 0x80:
        start += length & 0x7F
        if not 3 <= start <= min(6, len(der)):
            return None
        length = int.from_bytes(der[2:start], "big")
    end = start + length
    return None if end > len(der) else (der[start:end], der[end:])


def end_point(der: bytes) -> bytes | None:
    """
    Returns the `tls-server-end-point` channel binding data of the DER certificate `der`, or None
    for a signature algorithm whose hash it does not know.
    """
    whole = _element(der, _SEQUENCE)
    signed = _element(whole[0], _SEQUENCE) if whole and not whole[1] else None
    algorithm = _element(signed[1], _SEQUENCE) if signed else None
    oid = _element(algorithm[0], _OID) if algorithm else None
    name = _HASHES.get(oid[0].hex()) if oid else None
    return hashlib.new(name, der).digest() if name else None
