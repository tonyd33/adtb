bundle hash-1.0 pins 2 (17e82ac9ebd4d4a7f6ea59232324519c086ad2f807e738f8bf1636682d9605cc) edition "2026-10"
import auth
query hashes () -> Set Text = from i in identities.EmailPass select i.hash
