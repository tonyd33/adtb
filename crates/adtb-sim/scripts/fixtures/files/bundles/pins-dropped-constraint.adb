bundle blank-1.0 pins 3 (5d4b05e56003ae08849e680dfb03040c06c13d8d4873d5d9ee107e20826eced2) edition "2026-10"
import auth
query names () -> Set Text = from u in users select u.name
