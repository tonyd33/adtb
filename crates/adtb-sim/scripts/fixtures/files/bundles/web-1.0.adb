bundle web-1.0 pins 1 (8c51cb1119c443dca8943c1b8a1307c3c3595a343380c1cbc48d689dd1f429ba) edition "2026-10"
import auth
query names () -> Set Text = from u in users select u.name
txn add (n: Text) -> Key users =
  transact
    let u = insert users { name: n, tier: Free }
    return key u
