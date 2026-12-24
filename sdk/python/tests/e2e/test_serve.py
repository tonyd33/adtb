import os
import pwd
import secrets
import threading
import unittest
from collections.abc import Callable
from decimal import Decimal
from pathlib import Path
from typing import Any, ClassVar

import adtb
from adtb import Base, Field, Param, Record, RecordType, SetType, Type, Value
from adtb.wire import written

from ..served import PATIENCE, Home, given, run

SCHEMA = """module test
add module test
add type Item { id: Key items, name: Text }
  = Priced { price: Decimal 2 }
  | Free
add relation items : Item key id generate sequence unique (name)
"""

BUNDLE = """
query named (n: Text) -> Set { name: Text } =
  from i in items where i.name == n select { name: i.name }
txn add_free (n: Text) -> () = transact
  insert items.Free { name: n }
"""

NAMES = SetType(RecordType("", (Field("name", Base.Text),)))
UNIT = RecordType("", ())


class ServeTest(unittest.TestCase):
    home: ClassVar[Home]
    unix: ClassVar[adtb.Unix]
    tcp: ClassVar[adtb.Tcp]
    binding: ClassVar[adtb.Binding]
    password: ClassVar[str]

    @classmethod
    def setUpClass(cls) -> None:
        cls.home = Home()
        cls.addClassCleanup(cls.home.remove)
        cls.password = secrets.token_urlsafe(18)
        (cls.home.path / "0001.adt").write_text(SCHEMA)
        schema, db = str(cls.home.path / "0001.adt"), str(cls.home.path / "store.db")
        first = 'insert items.Priced { name: "a", price: 1.50 }\n'
        run("--create", "--schema", schema, db, text=first)
        digits = run(db, "-c", "from m in catalog::migrations select m.hash").strip()
        digest = digits.removeprefix("0x")
        cls.binding = adtb.Binding("web-1.0", adtb.Version(1, bytes.fromhex(digest)), "2026-10")
        bundle = cls.home.path / "web.adb"
        header = f'bundle web-1.0 pins 1 ({digest}) edition "2026-10"\nimport test\n'
        bundle.write_text(header + BUNDLE)
        run(db, "-c", "create role web")
        user = pwd.getpwuid(os.getuid()).pw_name
        run(db, "-c", f'map peer "{user}" on local to owner')
        socket, tcp = cls.home.serve(
            db,
            *("--bundle", str(bundle)),
            *("--unix", str(cls.home.path / "s"), "--tcp", "127.0.0.1:0"),
            *("--tls-cert", cls.tls("server.pem"), "--tls-key", cls.tls("server.key")),
            *("--tls-client-ca", cls.tls("ca.pem")),
            listeners=2,
        )
        cls.unix = adtb.Unix(socket)
        host, port = tcp.rsplit(":", 1)
        cls.tcp = adtb.Tcp(host, int(port), adtb.Tls(cls.tls("ca.pem")))
        with cls.connect() as c:
            for role in ("owner", "web"):
                param = Param("p", Base.Text, cls.password)
                c.text(f"alter role {role} password p", [param])

    @staticmethod
    def tls(name: str) -> str:
        return str(Path(given("ADTB_TLS")) / name)

    @classmethod
    def connect(cls, **options: Any) -> adtb.Client:
        """Connect as the owner over the Unix socket by `peer`, but for `options`."""
        good = {"address": cls.unix, "role": "owner", "auth": adtb.Peer(), "timeout": PATIENCE}
        return adtb.connect(**{**good, **options})

    def principal(self, **options: Any) -> Value:
        """Returns the principal the server records for a connection made with `options`."""
        with self.connect(**options) as c, self.connect() as owner:
            rows = owner.text("from s in sys::sessions select s").results[0].rows
            id = adtb.Key("sys::sessions", c.ready.connection)
            own = [r for r in rows if isinstance(r, Record) and r["id"] == id]
            self.assertEqual(len(own), 1)
            return own[0]["principal"]

    def test_each_mechanism_connects_as_its_role_over_the_transport_that_takes_it(self) -> None:
        password = adtb.Password(self.password)
        self.assertEqual(self.principal(), "owner")
        self.assertEqual(self.principal(auth=password), "owner")
        self.assertEqual(self.principal(address=self.tcp, auth=password), "owner")
        self.assertEqual(self.principal(address=self.tcp, auth=password, role="web"), "web")

    def test_every_failure_to_authenticate_is_refused_alike(self) -> None:
        identity = adtb.Tls(
            self.tls("ca.pem"), certificate=self.tls("client.pem"), key=self.tls("client.key")
        )
        presented = adtb.Tcp(self.tcp.host, self.tcp.port, identity)
        good, wrong = adtb.Password(self.password), adtb.Password(secrets.token_urlsafe(18))
        by_certificate = {"address": presented, "auth": adtb.Certificate()}
        refused: dict[str, dict[str, Any]] = {
            "a wrong password": {"auth": wrong},
            "a wrong password over TLS": {"address": self.tcp, "auth": wrong},
            "an unknown role": {"role": "nobody", "auth": good},
            "an unknown role over TLS": {"address": self.tcp, "role": "nobody", "auth": good},
            "an unmapped certificate": {**by_certificate, "role": "web"},
            "no certificate": {"address": self.tcp, "auth": adtb.Certificate(), "role": "web"},
            "a peer mapped to another role": {"role": "web"},
        }

        def alike(what: str, options: dict[str, Any]) -> None:
            with self.subTest(what), self.assertRaises(adtb.RefusedError) as caught:
                self.connect(**options).close()
            e = caught.exception
            self.assertEqual((e.code, e.reason, e.detail), (2, "AuthFailed", ""))

        for what, options in refused.items():
            alike(what, options)
        with self.connect() as c:
            c.text('map peer "CN=client" on tcp to web')
        self.assertEqual(self.principal(**by_certificate, role="web"), "web")
        alike("a certificate mapped to another role", {**by_certificate, "role": "owner"})

    def test_a_server_no_authority_of_the_clients_vouches_for_is_not_connected_to(self) -> None:
        for tls in (
            adtb.Tls(self.tls("client.pem")),
            adtb.Tls(self.tls("ca.pem"), name="localhost"),
        ):
            with self.assertRaises(adtb.ConnectError) as caught:
                self.connect(
                    address=adtb.Tcp(self.tcp.host, self.tcp.port, tls),
                    auth=adtb.Password(self.password),
                )
            self.assertEqual(caught.exception.reason, "transport")
            self.assertIn("CERTIFICATE_VERIFY_FAILED", str(caught.exception))

    def test_a_value_of_each_type_a_parameter_takes_comes_back_as_it_was_sent(self) -> None:
        values: list[tuple[Type, Value]] = [
            (Base.I8, -128),
            (Base.I16, 32767),
            (Base.I32, -5),
            (Base.I64, 2**63 - 1),
            (Base.F32, 1.5),
            (Base.F64, 0.1),
            (adtb.DecimalType(2), Decimal("-123.45")),
            (Base.Text, "é \U0001f600"),
            (Base.Bytes, b"\0\xff"),
            (Base.Instant, adtb.Instant(-1)),
            (Base.Date, adtb.Date(20_000)),
            (Base.Time, adtb.Time(1)),
            (Base.DateTime, adtb.DateTime(1)),
            (Base.Duration, adtb.Duration(-7)),
            (Base.Period, adtb.Period(1, -2)),
            (Base.ZonedDateTime, adtb.ZonedDateTime(adtb.DateTime(0), "UTC", 0)),
        ]
        text = 'from i in items where i.name == "a" select { v: p, o: Some { value: p }, b: True }'
        with self.connect() as c:
            for type, value in values:
                with self.subTest(type):
                    results = c.text(text, [Param("p", type, value)]).results
                    want = Record({"v": value, "o": value, "b": True})
                    self.assertEqual([r.rows for r in results], [[want]])

    def names(self, c: adtb.Client, name: str, **options: Any) -> list[Value]:
        """Returns the names the bundle's query `named` gives for `name`."""
        rows = c.call(1, c.encode(Base.Text, name), NAMES, **options).rows
        return [row["name"] for row in rows if isinstance(row, Record)]

    def add(self, c: adtb.Client, name: str, **options: Any) -> adtb.CallReply:
        """Call the bundle's transaction `add_free`."""
        return c.call(2, c.encode(Base.Text, name), UNIT, **options)

    def test_a_bound_connections_calls_and_transactions_take_effect_as_answered(self) -> None:
        password = adtb.Password(self.password)
        with self.connect(binding=self.binding, address=self.tcp, auth=password) as c:
            self.assertEqual(self.names(c, "a"), ["a"])
            added = self.add(c, "b")
            self.assertEqual((added.rows, added.end.attempts), ([None], 1))
            self.assertIsNotNone(added.end.commit)
            self.assertEqual(self.names(c, "b", after=added.end.commit), ["b"])
            with self.assertRaises(adtb.ServerError) as caught:
                self.add(c, "b")
            violated = caught.exception
            self.assertEqual((violated.kind, violated.reason), ("Rejected", "Violated"))

            rolled = c.begin()
            self.add(c, "c", txn=rolled)
            c.rollback(rolled)
            self.assertEqual(self.names(c, "c"), [])
            with self.assertRaises(adtb.ServerError) as caught:
                c.commit(rolled)
            self.assertEqual(caught.exception.reason, "UnknownTransaction")

            def work(txn: int) -> int:
                self.add(c, "c", txn=txn)
                return len(self.names(c, "c", txn=txn))

            done = c.transact(work, attempts=2)
            self.assertEqual((done.value, done.attempts, self.names(c, "c")), (1, 1, ["c"]))
            c.ping()

    def test_a_write_sent_again_under_its_request_number_takes_effect_once(self) -> None:
        options = {"binding": self.binding, "client_id": secrets.token_bytes(16)}
        with self.connect(**options) as c, self.connect(**options) as again:
            args = c.encode(Base.Text, "once")
            request = c.call_request(adtb.Numbers(0), 2, args, UNIT)
            first = c.send(request)
            self.assertIsNotNone(first.end.commit)
            self.assertEqual(again.send(request).end.commit, first.end.commit)

    def test_two_transactions_that_conflict_both_commit_one_of_them_run_again(self) -> None:
        met = threading.Barrier(2)
        attempts: list[int] = []
        with self.connect() as c:

            def run(own: str) -> None:
                runs = 0

                def work(txn: int) -> None:
                    nonlocal runs
                    runs += 1
                    rows = c.text("from i in items select i.name", txn=txn).results[0].rows
                    if runs == 1:
                        met.wait(PATIENCE)
                    name = Param("n", Base.Text, f"{own}{len(rows)}")
                    c.text("insert items.Free { name: n }", [name], txn=txn)

                attempts.append(c.transact(work, attempts=5).attempts)

            both = [threading.Thread(target=run, args=(own,)) for own in ("x", "y")]
            for thread in both:
                thread.start()
            for thread in both:
                thread.join(PATIENCE)
        self.assertEqual(sorted(attempts), [1, 2])

    def test_a_row_larger_than_the_credit_arrives_whole_over_each_transport(self) -> None:
        text = 'from i in items where i.name == "a" select p'
        ways: list[Callable[[], adtb.Client]] = [
            lambda: self.connect(credit=16384),
            lambda: self.connect(
                credit=16384, max_frame=16384, address=self.tcp, auth=adtb.Password(self.password)
            ),
        ]
        for connect in ways:
            with connect() as c:
                for length in (16_379, 16_380, 200_000):
                    long = "x" * length
                    results = c.text(text, [Param("p", Base.Text, long)]).results
                    self.assertTrue([r.rows for r in results] == [[long]], f"{length} bytes")
                c.ping()

    def test_results_past_the_credit_arrive_whole_on_streams_that_run_at_once(self) -> None:
        long = "x" * 10_000
        text = "\n".join(['from i in items where i.name == "a" select p'] * 10)
        with self.connect(credit=16384, max_frame=16384) as c:
            param = Param("p", Base.Text, long)
            for pending in [c.start_text(text, [param]) for _ in range(8)]:
                results = pending.result().results
                self.assertTrue([r.rows for r in results] == [[long]] * 10)
