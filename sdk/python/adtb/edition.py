import json
from pathlib import Path
from typing import Any, get_args

from .errors import DescriptorError, ErrorKind, MalformedError, ServerError
from .value import Codec, Prelude
from .wire import Reader, whole
from .wiretype import SumType, Type, decimal_of, members, text_of, type_of_json

FORMATS = (3,)
"""The descriptor format versions this client accepts."""

_KINDS: tuple[ErrorKind, ...] = get_args(ErrorKind.__value__)


def members_of(text: str) -> dict[str, Any]:
    """Returns the members of the descriptor `text`, refusing one of a version not in `FORMATS`."""
    held = None
    try:
        held = json.loads(text)
    except (ValueError, RecursionError):
        pass
    version = held.get("version") if isinstance(held, dict) else None
    if type(version) is not int or version not in FORMATS:
        raise DescriptorError(f"a descriptor's version is none of {FORMATS}, or it is no JSON")
    top = members(held, "a descriptor", "format", "version", "edition", "prelude", "bundle")
    if top["format"] != "adtb-descriptor":
        raise DescriptorError("the format is not adtb-descriptor")
    return top


def _sum(type: Type, name: str) -> SumType:
    if not isinstance(type, SumType):
        raise DescriptorError(f"the prelude's {name} is no sum")
    return type


class Edition:
    """
    The prelude of one edition, read from the descriptor of the edition alone: how its values are
    read and what its errors mean. Raises a DescriptorError for any other text.
    """

    def __init__(self, text: str) -> None:
        top = members_of(text)
        if top["bundle"] is not None:
            raise DescriptorError("an edition's descriptor has a bundle")
        self.name = text_of(top["edition"], "edition")
        prelude = members(
            top["prelude"], "prelude", "error", "notice", "principal", "bool", "option"
        )
        booleans = members(prelude["bool"], "bool", "False", "True")
        options = members(prelude["option"], "option", "None", "Some")
        self.codec = Codec(
            Prelude(
                false=decimal_of(booleans["False"], "False"),
                true=decimal_of(booleans["True"], "True"),
                none=decimal_of(options["None"], "None"),
                some=decimal_of(options["Some"], "Some"),
            )
        )
        self.principal = type_of_json(prelude["principal"])
        """The type of the prelude's default `Principal`."""
        self._notice = self.codec.variant(_sum(type_of_json(prelude["notice"]), "Notice"))
        error = _sum(type_of_json(prelude["error"]), "Error")
        if {c.name for c in error.ctors} != set(_KINDS):
            raise DescriptorError(f"the constructors of the prelude's Error are not {_KINDS}")
        self._reasons = {}
        for ctor in error.ctors:
            if [f.name for f in ctor.fields] != ["reason"]:
                raise DescriptorError(f"the prelude's {ctor.name} holds no reason alone")
            reasons = _sum(ctor.fields[0].type, ctor.name)
            needed = {"Retry": "Serialization", "Fatal": "Storage"}.get(ctor.name)
            if needed and needed not in {c.name for c in reasons.ctors}:
                raise DescriptorError(f"the edition's {ctor.name} lacks {needed}")
            kind = next(k for k in _KINDS if k == ctor.name)
            self._reasons[ctor.tag] = (kind, self.codec.variant(reasons))

    def failure(self, body: bytes) -> ServerError:
        """Returns the error the body of an Error after Ready holds."""
        value = whole(body, Reader.blob)

        def read(r: Reader) -> ServerError:
            found = self._reasons.get(r.uvarint())
            if found is None:
                raise MalformedError("the edition's Error has no constructor of an Error's tag")
            kind, reasons = found
            reason = reasons(r)
            return ServerError(kind, reason.ctor or "", dict(reason.fields), value)

        return whole(value, read)

    def check_notice(self, body: bytes) -> None:
        """Check that the body of a Push holds one of the edition's notices."""
        whole(whole(body, Reader.blob), self._notice)


def _held() -> tuple[Edition, ...]:
    # The descriptors every SDK reads, beside the directory of each.
    directory = Path(__file__).parents[2] / "editions"
    editions = []
    for path in sorted(directory.glob("*.json")):
        editions.append(Edition(path.read_text(encoding="utf-8")))
        if path.stem != editions[-1].name:
            raise DescriptorError(f"{path.name} describes another edition")
    if not editions:
        raise DescriptorError(f"{directory} holds no edition")
    return tuple(editions)


EDITIONS = _held()
"""The editions this client implements, oldest first."""


def edition(name: str) -> Edition | None:
    """Returns the edition named `name` if this client implements it."""
    return next((e for e in EDITIONS if e.name == name), None)
