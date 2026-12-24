import unittest

import adtb
from adtb.frames import Frame, Frames, Messages, framed
from adtb.messages import Got, Sent


def cut(data: bytes, size: int) -> list[Frame]:
    """Returns the frames of `data` when it arrives `size` bytes at once."""
    frames = Frames()
    out = []
    for at in range(0, len(data), size):
        frames.feed(data[at : at + size])
        while (frame := frames.next()) is not None:
            out.append(frame)
    return out


class FramesTest(unittest.TestCase):
    def test_a_message_is_written_as_frames_of_the_header_the_specification_lays_out(self) -> None:
        cases = [
            (framed(7, Sent.CALL, b"abc", 65536), "03000000 07000000 10 00 0000 616263"),
            (
                framed(1, Sent.CALL, b"abc", 2),
                "02000000 01000000 10 01 0000 6162 01000000 01000000 10 00 0000 63",
            ),
            (framed(1, Sent.CALL, b"ab", 2), "02000000 01000000 10 00 0000 6162"),
            (framed(0, Sent.GOODBYE, b"", 2), "00000000 00000000 06 00 0000"),
        ]
        for got, want in cases:
            self.assertEqual(got, bytes.fromhex(want))

    def test_frames_read_alike_however_their_bytes_are_cut(self) -> None:
        data = bytes.fromhex(
            "02000000 01000000 51 01 0000 6162"
            "01000000 02000000 54 00 0000 7a"
            "00000000 01000000 51 01 0000"
            "01000000 01000000 51 00 0000 63"
        )
        for size in range(1, len(data) + 1):
            messages = Messages()
            got = [(f.stream, f.kind, messages.join(f)) for f in cut(data, size)]
            whole = [m for m in got if m[2] is not None]
            self.assertEqual(whole, [(2, Got.END, b"z"), (1, Got.ROWS, b"abc")], size)

    def test_a_header_is_refused_by_itself_for_each_of_its_fields(self) -> None:
        streamed, control = {0x50, 0x51, 0x54, 0x55, 0x56}, {0x40, 0x41, 0x42, 0x43, 0x55}
        accepted = 0
        for kind in range(256):
            for stream, kinds in ((0, control), (1, streamed)):
                head = bytes([1, 0, 0, 0, stream, 0, 0, 0, kind, 0, 0, 0])
                if kind in kinds:
                    self.assertEqual(cut(head, 12), [])
                    accepted += 1
                else:
                    with self.assertRaises(adtb.MalformedError, msg=f"{kind} on {stream}"):
                        cut(head, 12)
        self.assertEqual(accepted, 10)
        bad = [f"00000000 01000000 51 {1 << bit:02x} 0000" for bit in range(1, 8)]
        bad += ["01400000 01000000 51 00 0000", "00000000 01000000 51 00 0100"]
        bad += ["00000000 01000000 51 00 0001"]
        for each in bad:
            with self.assertRaises(adtb.MalformedError, msg=each):
                cut(bytes.fromhex(each), 12)

    def test_inside_a_message_only_an_error_or_an_incomplete_end_ends_the_stream(self) -> None:
        whole = bytes.fromhex("0000000000000000 01 00 00 00")
        incomplete = bytes.fromhex("0000000000000000 01 00 00 01 01 00")
        ended = 0
        for kind in (Got.RESULT_TYPE, Got.END, Got.ERROR, Got.TXN_OPENED):
            for body in (whole, incomplete):
                for at in range(len(body) + 1):
                    messages = Messages()
                    messages.join(Frame(2, Got.ROWS, b"\1", more=True))
                    messages.join(Frame(1, Got.ROWS, b"\1\1", more=True))
                    parts = [Frame(1, kind, body[:at], more=True), Frame(1, kind, body[at:])]
                    if kind == Got.ERROR or (kind == Got.END and body is incomplete):
                        self.assertEqual([messages.join(p) for p in parts], [None, body])
                        self.assertEqual(messages.join(Frame(2, Got.ROWS, b"a")), b"\1a")
                        ended += 1
                    else:
                        with self.assertRaises(adtb.MalformedError):
                            for part in parts:
                                messages.join(part)
        self.assertEqual(ended, 13 + 15 + 15)

    def test_the_unfinished_messages_of_every_stream_share_one_bound(self) -> None:
        messages = Messages(8)
        for _ in range(3):
            # What a message held is given back once it is whole or its stream ends inside it.
            messages.join(Frame(1, Got.ROWS, bytes(5), more=True))
            messages.join(Frame(2, Got.ROWS, bytes(3), more=True))
            messages.join(Frame(1, Got.ROWS, b""))
            messages.join(Frame(2, Got.ERROR, b""))
        messages.join(Frame(1, Got.ROWS, bytes(5), more=True))
        messages.join(Frame(2, Got.ROWS, bytes(3), more=True))
        with self.assertRaises(adtb.MalformedError):
            messages.join(Frame(2, Got.ROWS, bytes(1), more=True))
