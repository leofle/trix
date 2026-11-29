#!/bin/sh
# Benchmark this tree against another commit, their runs interleaved:
#
#   benches/compare.sh [commit] [e2e options…]
#   benches/compare.sh origin/main --only key,flood --rounds 10
#
# Both are release builds. The other commit's source is unpacked and built in
# a folder of its own under target/bench-base, so nothing in this checkout
# moves, and cargo can't take one commit's build for another's: unpacked files
# have their commit's time, which is older than any build.
set -eu
cd "$(dirname "$0")/.."
base=origin/main
case "${1:-}" in
    '' | --*) ;;
    *) base=$1; shift ;;
esac
sha=$(git rev-parse --short=12 "$base^{commit}")
dir=$PWD/target/bench-base/$sha
if [ ! -d "$dir/src" ]; then
    mkdir -p "$dir/src.part"
    git archive "$sha" | tar -x -C "$dir/src.part"
    mv "$dir/src.part" "$dir/src"
fi
(cd "$dir/src" && CARGO_TARGET_DIR="$dir/build" cargo build --release --locked --bin trix)
cargo build --release --locked --bin trix
cp "$dir/build/release/trix" "$dir/trix"
cp "${CARGO_TARGET_DIR:-target}/release/trix" "$dir/trix-here"
# What a binary is made of. Two of one kind from two sources is a build that
# didn't happen, and every number after it would be a lie.
made_of="src assets themes build.rs Cargo.lock"
if cmp -s "$dir/trix" "$dir/trix-here"; then
    if ! git diff --quiet "$sha" -- $made_of || [ -n "$(git ls-files --others --exclude-standard -- $made_of)" ]; then
        echo "compare: both builds are the same binary, but their sources differ" >&2
        exit 1
    fi
    echo "both builds are the same binary, and so are their sources"
fi
echo "this machine's load: $(cut -d' ' -f1-3 /proc/loadavg 2>/dev/null || sysctl -n vm.loadavg)"
exec cargo bench --locked --bench e2e -- --trix "$sha=$dir/trix" --trix "here=$dir/trix-here" "$@"
