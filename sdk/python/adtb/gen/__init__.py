"""The generator of the code of a bundle's calls."""

from .generate import generate
from .names import RefusedError

__all__ = ["RefusedError", "generate"]
