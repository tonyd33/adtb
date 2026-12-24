"""Descriptors of bundles, as `adtb describe` writes them, made of the types of the SDK."""

import json
from pathlib import Path
from typing import Any

import adtb
from adtb.wiretype import Argument

EDITION = Path(__file__).parents[2] / "editions" / "2026-10.json"


def argument_json(arg: Argument) -> dict[str, object]:
    def fields(held: tuple[tuple[str, Argument], ...]) -> list[object]:
        return [{"name": name, "type": argument_json(type)} for name, type in held]

    kind: dict[str, object] = {"kind": arg.kind}
    match arg.kind:
        case "Decimal":
            return kind | {"scale": arg.scale}
        case "record":
            return kind | {"fields": fields(arg.cases[0][2])}
        case "sum":
            cases = [{"tag": str(t), "name": n, "fields": fields(held)} for t, n, held in arg.cases]
            return kind | {"ctors": cases}
        case "set":
            return kind | {"element": argument_json(arg.args[0])}
        case "tag":
            return kind | {"of": argument_json(arg.args[0])}
        case "key":
            return kind | {"relation": arg.name, "ctors": arg.ctors}
        case "declared":
            args = [argument_json(each) for each in arg.args]
            return kind | {"name": arg.name, "args": args, "ctors": arg.ctors}
    return kind


def type_json(type: adtb.Type) -> dict[str, object]:
    def fields(held: tuple[adtb.Field, ...]) -> list[object]:
        return [{"name": f.name, "type": type_json(f.type)} for f in held]

    match type:
        case adtb.Base():
            return {"kind": type.name}
        case adtb.DecimalType(scale):
            return {"kind": "Decimal", "scale": scale}
        case adtb.SetType(element):
            return {"kind": "set", "element": type_json(element)}
        case adtb.KeyType(relation, ids, value):
            ctors = [str(i) for i in ids]
            return {"kind": "key", "relation": relation, "ctors": ctors, "value": type_json(value)}
        case adtb.RecordType(name, held, args):
            kind: dict[str, object] = {"kind": "record", "fields": fields(held)}
        case adtb.SumType(name, ctors_, args):
            made = [{"tag": str(c.tag), "name": c.name, "fields": fields(c.fields)} for c in ctors_]
            kind = {"kind": "sum", "ctors": made}
        case adtb.NewtypeType(name, inner, args):
            kind = {"kind": "newtype", "inner": type_json(inner)}
    return kind | {"name": name, "args": [argument_json(a) for a in args]}


def call(
    name: str, result: adtb.Type, kind: str = "query", /, **params: adtb.Type
) -> dict[str, object]:
    """Returns a call as a descriptor states it, its ordinal left out."""
    given = [{"name": name, "type": type_json(type)} for name, type in params.items()]
    return {"name": name, "kind": kind, "params": given, "result": type_json(result)}


def described(*calls: dict[str, object], **changes: Any) -> str:
    """Returns the descriptor of the bundle `web-1.0` of `calls` in turn, `changes` made to it."""
    bundle = {
        "name": "web-1.0",
        "pins": {"position": "7", "hash": "0a" * 32},
        "catalog": None,
        "calls": [{"ordinal": i, **c} for i, c in enumerate(calls, 1)],
    }
    edition = json.loads(EDITION.read_text(encoding="utf-8"))
    return json.dumps({**edition, "bundle": bundle, **changes})
