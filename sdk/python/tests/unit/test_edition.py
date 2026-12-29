import unittest
from pathlib import Path

import adtb
from adtb.edition import edition

TEXT = (Path(__file__).parents[3] / "editions" / "2026-10.json").read_text(encoding="utf-8")


def body(value: str) -> bytes:
    held = bytes.fromhex(value)
    return bytes([len(held)]) + held


class EditionTest(unittest.TestCase):
    def test_a_descriptor_of_another_format_version_key_or_kind_is_refused(self) -> None:
        self.assertEqual(adtb.Edition(TEXT).name, "2026-10")
        changes = [
            ('"adtb-descriptor"', '"adtb-trace"'),
            ('"version": 3', '"version": 2'),
            ('"version": 3', '"version": 3.0'),
            ('"version": 3', '"version": "3"'),
            ('"version": 3', '"version": true'),
            ('"version": 3', '"version": 3, "added": 0'),
            ('"edition": "2026-10",', ""),
            ('"bundle": null', '"bundle": {}'),
            ('"kind": "Duration"', '"kind": "Interval"'),
            ('"kind": "Duration"', '"kind": "Duration", "scale": 1'),
            ('"tag": "59"', '"tag": 59'),
            ('"tag": "59"', '"tag": "60"'),
            ('"tag": "59"', '"tag": "059"'),
            ('"tag": "59"', '"tag": "٥"'),
            ('"name": "Fatal"', '"name": "Final"'),
            ('"notice": {', '"notices": {'),
            ('"name": "Serialization"', '"name": "Conflict"'),
            ('"name": "Storage"', '"name": "Disk"'),
        ]
        cases = ["", "{", "null", "[" * 100_000]
        for old, new in changes:
            self.assertIn(old, TEXT)
            cases.append(TEXT.replace(old, new, 1))
        for text in cases:
            with self.assertRaises(adtb.DescriptorError, msg=text[:200]):
                adtb.Edition(text)

    def test_an_error_reads_by_the_edition_and_one_it_lacks_is_malformed(self) -> None:
        known = edition("2026-10")
        assert known is not None
        overloaded = known.failure(body("31 3d 40420f0000000000"))
        self.assertEqual((overloaded.kind, overloaded.reason), ("Retry", "Overloaded"))
        self.assertEqual(overloaded.fields, {"retry_after": adtb.Duration(1_000_000)})
        self.assertEqual(overloaded.value.hex(), "313d40420f0000000000")
        self.assertFalse(overloaded.unsettled)
        cancelled = known.failure(body("32 4e"))
        self.assertEqual((cancelled.kind, cancelled.reason), ("Rejected", "Cancelled"))
        shutdown = known.failure(body("31 e103"))
        self.assertEqual((shutdown.reason, shutdown.unsettled), ("Shutdown", False))
        storage = known.failure(body("33 6b 0178"))
        self.assertEqual(
            (storage.kind, storage.reason, storage.unsettled), ("Fatal", "Storage", True)
        )
        committed = known.failure(body("32 eb03 0200000000000000 0010000000000000 0500000000000000 ed03"))
        self.assertEqual((committed.kind, committed.reason), ("Rejected", "RequestCommitted"))
        self.assertEqual(list(committed.fields), ["position", "unreturned"])
        self.assertFalse(committed.unsettled)
        for value in ("", "34 4e", "32 3b", "32 ff7f", "32 4e 00", "31 3d 40"):
            with self.assertRaises(adtb.MalformedError, msg=value):
                known.failure(body(value))
        with self.assertRaises(adtb.MalformedError):
            known.failure(bytes.fromhex("32 4e"))
