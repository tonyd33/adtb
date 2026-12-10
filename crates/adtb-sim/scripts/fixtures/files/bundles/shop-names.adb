bundle shop-1.0 pins 2 (20abe6a76df32ee5c58f4959ba1247288e35bb3b7fa9cad282de0ad08f3aca2e) edition "2026-10"
import shop
query names () -> Set Text = from c in customers select c.name
