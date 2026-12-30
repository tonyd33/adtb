from __future__ import annotations

import errno
import ssl
from typing import TYPE_CHECKING, Any, Literal

if TYPE_CHECKING:
    from .messages import End
    from .request import Request
    from .value import Value


class AdtbError(Exception):
    """An error of this client. Its text holds nothing a caller passed or a server sent."""

    @property
    def unsettled(self) -> bool:
        """
        Whether a request carrying a number may have committed although no reply said so. Send that
        request again unchanged to learn its outcome. A Begin, a Rollback and a call inside an
        interactive transaction commit nothing, whatever this says.
        """
        raise NotImplementedError

    def __init_subclass__(cls) -> None:
        super().__init_subclass__()
        if "unsettled" not in vars(cls):
            raise TypeError(f"{cls.__name__} does not state unsettled")


class MalformedError(AdtbError):
    """The server's bytes break the protocol. The connection is closed."""

    unsettled = True


class EncodeError(AdtbError):
    """
    A request states a value that is not of its type, or options that exclude each other. It names
    the parameter, field or option.
    """

    unsettled = False

    def within(self, where: str) -> None:
        """Say that it is about `where`, which holds what it named before."""
        self.args = (f"{where}: {self}",)


class DescriptorError(AdtbError):
    """A descriptor is not one this client accepts."""

    unsettled = False


class ConversionError(AdtbError):
    """A value has no equal of the host type it is converted to or from."""

    unsettled = False


type ConnectReason = Literal[
    "plaintext", "options", "unbindable", "scram", "edition", "transport", "timeout", "closed"
]
type LostReason = Literal["closed", "timeout", "transport"]


class ConnectError(AdtbError):
    """No connection was made, for a reason other than the server's refusal."""

    unsettled = False

    def __init__(self, reason: ConnectReason, message: str) -> None:
        super().__init__(message)
        self.reason: ConnectReason = reason


class RefusedError(AdtbError):
    """
    The server refused the handshake. `detail` is the text it sent, which the error does not show
    but for the versions of a refusal of the protocol, beside the one this client speaks.
    """

    unsettled = False

    def __init__(self, code: int, reason: str, detail: str, shown: str = "") -> None:
        super().__init__(f"{reason}: {shown}" if shown else reason)
        self.code = code
        self.reason = reason
        self.detail = detail


class ConnectionLostError(AdtbError):
    """The connection ended before the reply."""

    unsettled = True

    def __init__(self, reason: LostReason, message: str) -> None:
        super().__init__(message)
        self.reason: LostReason = reason


class IncompleteError(AdtbError):
    """
    The call took effect, but not all of its result arrived. `rows` holds the elements that did.
    """

    unsettled = False

    def __init__(self, rows: list[Any], end: End) -> None:
        super().__init__("the call took effect but not all of its result arrived")
        self.rows = rows
        self.end = end


class UnwrittenError(AdtbError):
    """The connection had ended before any byte of the request was written."""

    unsettled = False


type ErrorKind = Literal["Retry", "Rejected", "Fatal"]


class ServerError(AdtbError):
    """
    The server answered the request with Error. `kind` is the constructor of the prelude sum
    `Error`, `reason` its reason's, `fields` the reason's fields and `value` the Error's encoding.
    """

    def __init__(
        self, kind: ErrorKind, reason: str, fields: dict[str, Value], value: bytes
    ) -> None:
        super().__init__(f"{kind} {{ {reason} }}")
        self.kind: ErrorKind = kind
        self.reason = reason
        self.fields = fields
        self.value = value

    @property
    def is_serialization(self) -> bool:
        return self.kind == "Retry" and self.reason == "Serialization"

    @property
    def unsettled(self) -> bool:
        """
        True for `Fatal { Storage }`, which leaves in doubt whether the request committed. The one
        other failure that can answer a request that committed, `Rejected { RequestCommitted }`,
        says that it did.
        """
        return self.kind == "Fatal" and self.reason == "Storage"


class UnsettledError(AdtbError):
    """A Commit whose outcome is unknown. Send `request` again to learn it."""

    unsettled = True

    def __init__(self, request: Request[Any]) -> None:
        super().__init__("the outcome of a Commit is unknown")
        self.request = request


def code_of(error: Exception) -> str:
    """Returns the symbol of the failure `error`, whose text can quote what the caller passed."""
    if isinstance(error, ssl.SSLError) and error.reason:
        return error.reason
    number = error.errno if isinstance(error, OSError) else None
    return errno.errorcode.get(number or 0, type(error).__name__)
