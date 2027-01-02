#!/bin/sh
# The tests of a workspace with all features, after the step that ran them with the default features.
#
#   sh ci/test-all-features.sh MANIFEST [--offline]        (from the repository's root)
#
# Code behind a switch is code too. But when the default features of all packages together already switch everything on, cargo builds the same
# test programs in both ways, and a second run shows nothing new. So this compares what cargo built, and then says that there is nothing to run.
# Whenever it cannot tell, the tests run.
#
# Exit: the one of cargo test, or 0 when there was nothing to run.
set -u

manifest=${1:-}
case "$#:${2:-}" in
    1: | 2:--offline) ;;
    *)
        echo "usage: test-all-features.sh MANIFEST [--offline]"
        exit 2
        ;;
esac
shift

# built FILE [--all-features]: cargo's list of all that the tests are built from.
built() {
    list=$1
    shift
    cargo test --manifest-path "$manifest" --workspace "$@" --no-run --message-format=json-render-diagnostics > "$list"
}

same=
if tmp=$(mktemp -d "${TMPDIR:-/tmp}/test-all-features.XXXXXX"); then
    trap 'rm -rf "$tmp"' EXIT
    trap 'exit 130' HUP INT TERM
    # Prints the number of test programs, and only when both lists are the same: packages, features, file names, answers of the build scripts.
    if built "$tmp/default" --locked "$@" && built "$tmp/all" --all-features --locked "$@"; then
        same=$(python3 -I -B -c '
import json, sys
def read(path):
    rows = [json.loads(line) for line in open(path, encoding="utf-8")]
    for row in rows:
        row.pop("fresh", None)          # whether cargo built it just now
    return {json.dumps(row, sort_keys=True) for row in rows}, {row["executable"] for row in rows if row.get("executable") and row["profile"]["test"]}
default, programs = read(sys.argv[1])
if programs and default == read(sys.argv[2])[0]:
    print(len(programs))
' "$tmp/default" "$tmp/all") || same=
    fi
    rm -rf "$tmp"
fi
if [ -n "$same" ]; then
    echo "test-all-features: cargo builds the same $same test programs as with the default features, and they ran in the step before: nothing to run"
    exit 0
fi
exec cargo test --manifest-path "$manifest" --workspace --all-features --locked "$@"
