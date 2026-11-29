#!/bin/sh
# Benchmark this tree against another commit, their runs interleaved:
#
#   benches/compare.sh [commit] [e2e options…]
#   benches/compare.sh origin/main --only key,flood --rounds 10
#
# Both are release builds. The other commit's source is unpacked and built
# under target/bench-base, so nothing in this checkout moves.
set -eu
cd "$(dirname "$0")/.."
base=origin/main
case "${1:-}" in
    '' | --*) ;;
    *) base=$1; shift ;;
esac
sha=$(git rev-parse --short "$base^{commit}")
src=target/bench-base/src-$sha
if [ ! -d "$src" ]; then
    mkdir -p "$src.part"
    git archive "$sha" | tar -x -C "$src.part"
    mv "$src.part" "$src"
fi
(cd "$src" && CARGO_TARGET_DIR="$OLDPWD/target/bench-base/build" cargo build --release --locked --bin trix)
cp target/bench-base/build/release/trix "target/bench-base/trix-$sha"
cargo build --release --locked --bin trix
cp target/release/trix target/bench-base/trix-here
echo "this machine's load: $(cut -d' ' -f1-3 /proc/loadavg 2>/dev/null || sysctl -n vm.loadavg)"
exec cargo bench --locked --bench e2e -- --trix "$sha=target/bench-base/trix-$sha" --trix "here=target/bench-base/trix-here" "$@"
