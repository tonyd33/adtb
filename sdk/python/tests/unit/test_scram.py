import base64
import hashlib
import unittest

import adtb
from adtb.cert import end_point
from adtb.scram import Scram, prove

ZEROS = bytes(18)
NONCE = base64.b64encode(ZEROS).decode()


class ScramTest(unittest.TestCase):
    def test_the_proof_and_signature_are_those_of_the_rfc_7677_exchange(self) -> None:
        nonce = "rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0"
        salt = "W22ZaJ0SNY7soEsUEjb6gQ=="
        auth = (
            f"n=user,r=rOprNGfwEbeRWgbNEkqO,r={nonce},s={salt},i=4096,c=biws,r={nonce}"
        )
        proof, signature = prove("pencil", base64.b64decode(salt), 4096, auth)
        self.assertEqual(base64.b64encode(proof), b"dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=")
        self.assertEqual(
            base64.b64encode(signature), b"6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4="
        )

    def test_a_password_proves_alike_in_every_form_nfkc_maps_to_one(self) -> None:
        self.assertEqual(prove("ﬁle", b"\0", 4096, "auth"), prove("file", b"\0", 4096, "auth"))

    def test_a_challenge_is_answered_only_when_it_is_well_formed(self) -> None:
        good = f"r={NONCE}more,s=AAAA,i=4096"
        answer = Scram("pencil", None, ZEROS).last(good.encode())
        self.assertTrue(answer.startswith(f"c=biws,r={NONCE}more,p=".encode()))
        Scram("pencil", None, ZEROS).last(f"{good},x=1".encode())
        for challenge in (
            f"r={NONCE}more,s=AAAA,i=4095",
            f"r={NONCE}more,s=AAAA,i=1000001",
            f"r={NONCE}more,s=AAAA,i=04096",
            f"r={NONCE}more,s=AAA,i=4096",
            f"r={NONCE}more,s=A AAA,i=4096",
            f"r={NONCE}more,s=éAAA,i=4096",
            f"r={NONCE},s=AAAA,i=4096",
            "r=other,s=AAAA,i=4096",
            f"m=x,{good}",
            f"{good}x",
            "",
        ):
            with self.subTest(challenge), self.assertRaises(adtb.ConnectError):
                Scram("pencil", None, ZEROS).last(challenge.encode())

    def test_a_server_is_believed_only_once_it_signs_the_exchange(self) -> None:
        scram = Scram("pencil", b"\1\2", ZEROS)
        self.assertEqual(scram.mechanism, "SCRAM-SHA-256-PLUS")
        self.assertEqual(scram.first(), f"p=tls-server-end-point,,n=,r={NONCE}".encode())
        with self.assertRaises(adtb.ConnectError):
            scram.verify(b"v=AAAA")
        challenge = f"r={NONCE}x,s=AAAA,i=4096"
        bound = base64.b64encode(b"p=tls-server-end-point,,\1\2").decode()
        last = scram.last(challenge.encode()).decode()
        self.assertTrue(last.startswith(f"c={bound},r={NONCE}x,p="), last)
        auth = f"n=,r={NONCE},{challenge},c={bound},r={NONCE}x"
        _, signature = prove("pencil", bytes(3), 4096, auth)
        signed = f"v={base64.b64encode(signature).decode()}"
        scram.verify(signed.encode())
        for other in (f"v={'A' * 43}=", "v=", "e=other-error", f"{signed},x=1", signed[1:], ""):
            with self.subTest(other), self.assertRaises(adtb.ConnectError):
                scram.verify(other.encode())
        with self.assertRaises(adtb.ConnectError):
            scram.last(challenge.encode())

    def test_the_end_point_data_is_the_certificates_hash_under_its_signatures_hash(self) -> None:
        def certificate(oid: str) -> bytes:
            held = bytes.fromhex(oid)
            algorithm = bytes([0x30, len(held) + 2, 0x06, len(held)]) + held
            body = bytes.fromhex("30 03 02 01 05") + algorithm + bytes.fromhex("03 02 00 00")
            return bytes([0x30, 0x81, len(body)]) + body

        cases = {
            "2a864886f70d010104": "sha256",
            "2a864886f70d010105": "sha256",
            "2a864886f70d01010b": "sha256",
            "2a864886f70d01010c": "sha384",
            "2a864886f70d01010d": "sha512",
            "2a8648ce3d0401": "sha256",
            "2a8648ce3d040302": "sha256",
            "2a8648ce3d040303": "sha384",
            "2a8648ce3d040304": "sha512",
            "2b6570": "sha256",
        }
        for oid, name in cases.items():
            der = certificate(oid)
            self.assertEqual(end_point(der), hashlib.new(name, der).digest(), oid)
            for size in range(len(der)):
                self.assertIsNone(end_point(der[:size]), f"{oid} cut to {size} bytes")
            self.assertIsNone(end_point(der + b"\0"))
        for oid in ("2b6571", "2a864886f70d01010a"):
            self.assertIsNone(end_point(certificate(oid)), "Ed448 and RSASSA-PSS")
