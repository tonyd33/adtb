"""
Write the Python source of the calls of a bundle from its descriptor, which `adtb describe` writes.
Exit with 2, writing nothing, when the descriptor gives none.
"""

import argparse
import sys
from pathlib import Path

from ..errors import DescriptorError
from . import RefusedError, generate


def main() -> int:
    parser = argparse.ArgumentParser(prog="python3 -m adtb.gen", description=__doc__)
    parser.add_argument("descriptor", type=Path, help="the file `adtb describe` wrote")
    parser.add_argument("--out", type=Path, help="write to this file, else to standard output")
    args = parser.parse_args()
    try:
        code = generate(args.descriptor.read_text(encoding="utf-8")).encode()
        if args.out is None:
            sys.stdout.buffer.write(code)
        else:
            args.out.write_bytes(code)
    except (RefusedError, DescriptorError, OSError, UnicodeError) as e:
        print(f"adtb: {e}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
