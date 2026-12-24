import importlib.util
import sys
from pathlib import Path
from typing import Any


def imported(path: Path) -> Any:
    """Returns the module the file at `path` holds."""
    spec = importlib.util.spec_from_file_location(path.stem, path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[path.stem] = module
    try:
        spec.loader.exec_module(module)
    finally:
        del sys.modules[path.stem]
    return module
