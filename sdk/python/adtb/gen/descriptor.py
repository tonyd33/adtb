import json
import re
from dataclasses import dataclass
from itertools import pairwise
from typing import get_args

from ..edition import Edition, edition, members_of
from ..errors import DescriptorError
from ..messages import Binding, Kind
from ..wire import Version
from ..wiretype import Field, Type, array_of, decimal_of, members, text_of, type_of_json
from .names import RefusedError


@dataclass(frozen=True, slots=True)
class BundleCall:
    """One callable of a bundle."""

    ordinal: int
    name: str
    kind: Kind
    params: tuple[Field, ...]
    result: Type


@dataclass(frozen=True, slots=True)
class Bundle:
    """What the descriptor of a bundle states of it."""

    binding: Binding
    calls: tuple[BundleCall, ...]


def _version_of(json: object, what: str) -> Version:
    held = members(json, what, "position", "hash")
    digits = text_of(held["hash"], f"the hash of {what}")
    if not re.fullmatch("[0-9a-f]{64}", digits):
        raise DescriptorError(f"the hash of {what} is no 64 hexadecimal digits")
    return Version(decimal_of(held["position"], f"the position of {what}"), bytes.fromhex(digits))


def _call_of(json: object) -> BundleCall:
    call = members(json, "a call", "ordinal", "name", "kind", "params", "result")
    ordinal, result = call["ordinal"], call["result"]
    if type(ordinal) is not int or ordinal < 1:
        raise DescriptorError("an ordinal is no positive integer")
    kind = next((k for k in get_args(Kind.__value__) if k == call["kind"]), None)
    if kind is None:
        raise DescriptorError("a call is of no kind this client knows")
    params = []
    for each in array_of(call["params"], "params"):
        param = members(each, "a parameter", "name", "type")
        params.append(Field(text_of(param["name"], "a name"), type_of_json(param["type"])))
    # The set a result is counts no level, as its elements alone have a type on the wire.
    outer = 0 if isinstance(result, dict) and result.get("kind") == "set" else 1
    of = type_of_json(result, outer)
    return BundleCall(ordinal, text_of(call["name"], "name"), kind, tuple(params), of)


def read_bundle(text: str) -> Bundle:
    """Returns the bundle the descriptor `text` states, raising a DescriptorError for any other."""
    top = members_of(text)
    # An edition's descriptor differs from a bundle's by its member `bundle` alone.
    stated = Edition(json.dumps({**top, "bundle": None}))
    known = edition(stated.name)
    if known is None:
        raise RefusedError(f'this SDK does not implement the edition "{stated.name}"')
    if known.codec.prelude != stated.codec.prelude:
        raise DescriptorError(f"the ids of Bool or Option are not those of {known.name}")
    held = members(top["bundle"], "bundle", "name", "pins", "catalog", "calls")
    calls = tuple([_call_of(each) for each in array_of(held["calls"], "calls")])
    if any(a.ordinal >= b.ordinal for a, b in pairwise(calls)):
        raise DescriptorError("the calls are not in ordinal order")
    name = text_of(held["name"], "name")
    if not re.fullmatch("[a-z][a-z0-9_-]*-[0-9][0-9.]*", name):
        raise RefusedError(f"the bundle's name {json.dumps(name)} is no FAMILY-VERSION")
    binding = Binding(
        name,
        _version_of(held["pins"], "pins"),
        known.name,
        None if held["catalog"] is None else _version_of(held["catalog"], "catalog"),
    )
    return Bundle(binding, calls)
