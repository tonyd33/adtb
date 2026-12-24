"""What no error may hold: a value a caller passed or a server sent."""

import unittest

import adtb


def silent(test: unittest.TestCase, error: BaseException | None, *held: str) -> None:
    """Assert that nothing `error` and the errors it stems from say or were made of holds `held`."""
    left = [error]
    while left:
        e = left.pop()
        if e is None:
            continue
        test.assertIsInstance(e, adtb.AdtbError, f"a context of another library: {type(e)}")
        attributes = {k: v for k, v in vars(e).items() if k != "request"}
        shown = f"{e}\n{e!r}\n{e.args!r}\n{attributes!r}\n{getattr(e, '__notes__', '')}"
        for each in held:
            test.assertNotIn(each, shown)
        left += [e.__cause__, e.__context__]
