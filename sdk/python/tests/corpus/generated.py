import re
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import adtb
from adtb.gen import generate
from adtb.gen.descriptor import BundleCall, read_bundle

from ..imported import imported


@dataclass(frozen=True, slots=True)
class Made:
    """A call as the descriptor states it with the function generated for it."""

    stated: BundleCall
    function: adtb.Function[..., Any]
    call: adtb.Call[Any]
    """A call that holds the host of each argument, and None for its value."""


@dataclass(frozen=True, slots=True)
class Generated:
    """The code generated for one bundle, its calls by ordinal."""

    binding: adtb.Binding
    calls: dict[int, Made]


def generated(text: str, path: Path) -> Generated:
    """Generate the code of the descriptor `text` as the new file `path` and import it."""
    with path.open("x", encoding="utf-8") as file:
        file.write(generate(text))
    module = imported(path)
    calls = {}
    for stated in read_bundle(text).calls:
        function = getattr(module, stated.name, None)
        if not isinstance(function, adtb.Function):
            raise ValueError(f"the generated code has no call {stated.name}")
        call = function.of(**{p.name: None for p in stated.params})
        if (call.ordinal, call.kind) != (stated.ordinal, stated.kind):
            raise ValueError(f"the generated code of {stated.name} makes another call")
        calls[stated.ordinal] = Made(stated, function, call)
    return Generated(module.BINDING, calls)


def bundles_of(at: Path, name: str, into: Path) -> dict[str, Generated]:
    """
    Generate and import the code of each descriptor of the trace at `at` in the directory `into`,
    its files named for the trace `name`. Returns it by its bundle's name.
    """
    out = {}
    for path in sorted((at / "bundles").glob("*.json")):
        file = re.sub("[^A-Za-z0-9]", "_", f"t_{name}__{path.stem}") + ".py"
        made = generated(path.read_text(encoding="utf-8"), into / file)
        if made.binding.bundle != path.stem:
            raise ValueError(f"{path.name} describes {made.binding.bundle}")
        out[path.stem] = made
    return out
