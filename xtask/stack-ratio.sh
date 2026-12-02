#!/usr/bin/env bash
# Usage: xtask/stack-ratio.sh TEST...
#
# For each TEST of adtb-sim's `server` test binary that runs its body in a child of the binary on
# a stack it sets, build the binary in the test and the dev profile and print the least stack, to
# 4 KiB, on which the child passes in each, and the ratio of the dev profile's to the test
# profile's. TEST is a name below `server_adhoc::`. Run it in the dev shell from the workspace root.
set -euo pipefail

[[ $# -gt 0 ]] || { echo "usage: xtask/stack-ratio.sh TEST..." >&2; exit 2; }
target=$(cargo metadata --locked --format-version 1 --no-deps | jq -r .target_directory)
log="$target/stack-ratio.log"

binary() {
    cargo nextest list --locked --cargo-profile "$1" -p adtb-sim --test server \
        --list-type binaries-only --message-format json --cargo-quiet |
        jq -r '."rust-binaries"[]."binary-path"'
}

# Run TEST of BINARY on threads of STACK bytes. The binary runs the test's body only in a child
# of the process named by ADTB_ON_REDUCED_STACK, here the (sub)shell running it.
passes() {
    local binary=$1 test=$2 stack=$3
    if ADTB_ON_REDUCED_STACK=$BASHPID RUST_MIN_STACK=$stack "$binary" --exact "server_adhoc::$test" \
        --nocapture >"$log" 2>&1; then
        grep -q '^test result: ok\. 1 passed' "$log" ||
            { echo "$test: no test of that name passed in $binary" >&2; exit 1; }
    else
        return 1
    fi
}

least() {
    local binary=$1 test=$2 low=4096 high=$((64 << 20))
    passes "$binary" "$test" "$high" ||
        { echo "$test fails on $high bytes in $binary; see $log" >&2; exit 1; }
    ! passes "$binary" "$test" "$low" ||
        { echo "$test passes on $low bytes in $binary" >&2; exit 1; }
    while ((high - low > 4096)); do
        local mid=$(((low + high) / 2 / 4096 * 4096))
        if passes "$binary" "$test" "$mid"; then high=$mid; else low=$mid; fi
    done
    echo "$high"
}

test_binary=$(binary test)
dev_binary=$(binary dev)
for test in "$@"; do
    in_test=$(least "$test_binary" "$test")
    in_dev=$(least "$dev_binary" "$test")
    echo "$test test=$in_test dev=$in_dev ratio=$(jq -n "$in_dev / $in_test * 100 | round / 100")"
done
