bundle hash-1.0 pins 2 (312af5a22883e1f34eb93175f522db97ad1b0699ecd929e6fb5d491c340624c3) edition "2026-10"
import auth
query hashes () -> Set Text = from i in identities.EmailPass select i.hash
