bundle subs-1.0 pins 1 (8c51cb1119c443dca8943c1b8a1307c3c3595a343380c1cbc48d689dd1f429ba) edition "2026-10"
import auth
query subs () -> Set Text =
  from i in identities select match i
    | EmailPass e -> e.email
    | Google g -> g.gid
    | Apple a -> a.sub
