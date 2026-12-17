bundle blank-1.0 pins 3 (5b09abdac14e03921b63f0c931a27d646c13b4fdab7eb8f0d4f6049740099300) edition "2026-10"
import auth
query names () -> Set Text = from u in users select u.name
