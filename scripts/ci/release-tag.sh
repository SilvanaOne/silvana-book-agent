#!/bin/sh
# Checks a pushed release tag of silvana-book-agent, in a checkout that has the
# tag object and the history of origin/main (actions/checkout with
# fetch-depth: 0 and ref: github.ref):
#   - the tag is annotated;
#   - it points at <commit>, the commit the run was started for;
#   - [workspace.package] version in that commit's Cargo.toml is X.Y.Z in
#     digits, and the tag name is "v" + that version;
#   - that commit is on origin/main.
#
#   sh scripts/ci/release-tag.sh <tag name> <commit>
#
# Exit status: 0 the tag passes; 1 it does not; 2 the check could not run.

set -u

die() {
    echo "release-tag: $*" >&2
    exit 2
}

[ $# -eq 2 ] || die "usage: release-tag.sh <tag name> <commit>"
TAG=$1
SHA=$2
ROOT=$(git rev-parse --show-toplevel 2>/dev/null) || {
    HERE=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P) || die "cannot find scripts/ci"
    ROOT=$(CDPATH='' cd -- "$HERE/../.." && pwd -P) || die "cannot find the repository root"
}
cd "$ROOT" || die "cannot enter $ROOT"

status=0
fail() {
    echo "release-tag: $*"
    if [ "${GITHUB_ACTIONS:-}" = true ]; then
        printf '::error title=release tag %s::%s\n' "$TAG" "$*"
    fi
    status=1
}

version_at() {
    git show "$1:Cargo.toml" 2>/dev/null | awk '
    done { next }
    /^[ \t]*\[/ { h = $0; sub(/#.*$/, "", h); gsub(/[ \t\r]/, "", h); in_pkg = (h == "[workspace.package]"); next }
    in_pkg && /^[ \t]*version[ \t]*=/ {
        v = $0; sub(/^[ \t]*version[ \t]*=[ \t]*/, "", v); q = substr(v, 1, 1)
        if (q == "\"" || q == "\047") { v = substr(v, 2); i = index(v, q); if (i > 0) print substr(v, 1, i - 1) }
        done = 1
    }'
}

git rev-parse --verify --quiet "refs/tags/$TAG" > /dev/null || die "refs/tags/$TAG is not in this checkout"
type=$(git cat-file -t "refs/tags/$TAG") || die "cannot read refs/tags/$TAG"
commit=$(git rev-parse --verify --quiet "refs/tags/$TAG^{commit}") || die "refs/tags/$TAG does not lead to a commit"
want=$(git rev-parse --verify --quiet "$SHA^{commit}") || die "$SHA is not a commit of this checkout"

if [ "$type" = tag ]; then
    echo "release-tag: $TAG is annotated: $(git for-each-ref --format='%(taggername) %(taggerdate:iso8601)' "refs/tags/$TAG")"
else
    fail "$TAG is a lightweight tag (a $type); release tags are annotated: git tag -a $TAG"
fi
[ "$commit" = "$want" ] || fail "$TAG points at $commit, but this run is for $want (was the tag moved?)"

version=$(version_at "$commit")
[ -n "$version" ] || die "cannot read [workspace.package] version from Cargo.toml at $commit"
printf '%s\n' "$version" | grep -E -q '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$' ||
    fail "the workspace version '$version' is not a release version X.Y.Z in digits"
[ "$TAG" = "v$version" ] || fail "$TAG does not match the workspace version $version: the tag must be v$version"

git rev-parse --verify --quiet refs/remotes/origin/main > /dev/null ||
    die "origin/main is not in this checkout (fetch-depth: 0 fetches it)"
git merge-base --is-ancestor "$commit" refs/remotes/origin/main
case $? in
    0) echo "release-tag: $commit is on main" ;;
    1) fail "$commit is not on main; tag a commit of main" ;;
    *) die "git merge-base failed" ;;
esac

[ "$status" -eq 0 ] && echo "release-tag: ok: $TAG is annotated, names version $version and tags $commit on main"
exit "$status"
