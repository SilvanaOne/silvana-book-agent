#!/bin/sh
# Publishes the Cloud Agent GitHub release and its five release assets for a
# pushed tag vX.Y.Z, in the publish job of .github/workflows/release.yml after
# release-tag, test and all three native build jobs have passed:
#   1. checks the checked-out tag again with scripts/ci/release-tag.sh;
#   2. checks that all five assets exist and are non-empty, checksums.txt
#      verifies all three archives and install.sh, and each archive unpacks a
#      regular executable cloud-agent file at its root;
#   3. checks existing GitHub releases for the tag: exits 0 if already published
#      (so re-runs are idempotent) and refuses if a draft release exists;
#   4. runs gh release create --verify-tag --title "Cloud Agent <tag>" with the
#      install.sh instructions, --generate-notes and all five assets.
#
#   sh scripts/ci/release-publish.sh <tag name> <commit> <asset-dir>
#
# Needs GH_TOKEN (or GITHUB_TOKEN) in the environment, or gh logged in.
# REPO defaults to GITHUB_REPOSITORY, or SilvanaOne/silvana-book-agent.
#
# Exit status: 0 published (or already published); 1 refused or failed;
# 2 cannot run or cannot check.

set -u

NAME=release-publish
REPO=${GITHUB_REPOSITORY:-SilvanaOne/silvana-book-agent}
ARCHIVES="cloud-agent-arm64-linux.tar.gz cloud-agent-x86_64-linux.tar.gz cloud-agent-macos-silicon.tar.gz"
FILES="$ARCHIVES install.sh checksums.txt"

say() { echo "$NAME: $*"; }
annotate_error() {
    if [ "${GITHUB_ACTIONS:-}" = true ] && [ -n "${TAG:-}" ]; then
        printf '::error title=release %s::%s\n' "$TAG" "$*"
    fi
}
refuse() {
    echo "$NAME: refused: $*" >&2
    annotate_error "$*"
    exit 1
}
cannot() {
    echo "$NAME: cannot $*" >&2
    annotate_error "cannot $*"
    exit 2
}

TAG=
[ $# -eq 3 ] || cannot "run: usage: release-publish.sh <tag name> <commit> <asset-dir>"
TAG=$1
SHA=$2
ASSET_ARG=$3
[ -n "$TAG" ] && [ -n "$SHA" ] && [ -n "$ASSET_ARG" ] ||
    cannot "run: usage: release-publish.sh <tag name> <commit> <asset-dir>"

HERE=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P) || cannot "run: cannot find scripts/ci"
ROOT=$(CDPATH='' cd -- "$HERE/../.." && pwd -P) || cannot "run: cannot find the repository root"
cd "$ROOT" || cannot "run: cannot enter $ROOT"

for tool in git awk tar gh; do
    command -v "$tool" > /dev/null 2>&1 || cannot "run: $tool is not on PATH"
done
if command -v sha256sum > /dev/null 2>&1; then
    check_sums() { (cd "$1" && sha256sum -c checksums.txt); }
elif command -v shasum > /dev/null 2>&1; then
    check_sums() { (cd "$1" && shasum -a 256 -c checksums.txt); }
else
    cannot "run: neither sha256sum nor shasum is on PATH"
fi
if [ -z "${GH_TOKEN:-}${GITHUB_TOKEN:-}" ]; then
    gh auth status --active --hostname github.com > /dev/null 2>&1 ||
        cannot "check: GH_TOKEN is not set and gh is not logged in"
fi

# 1. The tag object in this checkout.
sh "$HERE/release-tag.sh" "$TAG" "$SHA"
case $? in
    0) ;;
    1) refuse "the tag $TAG does not pass scripts/ci/release-tag.sh (see above)" ;;
    *) cannot "check: scripts/ci/release-tag.sh could not check $TAG (see above)" ;;
esac

# 2. The five release assets and checksums.txt.
[ -d "$ASSET_ARG" ] || refuse "asset directory '$ASSET_ARG' does not exist"
ASSET_DIR=$(CDPATH='' cd -- "$ASSET_ARG" && pwd -P) || cannot "run: cannot enter $ASSET_ARG"
for f in $FILES; do
    [ -s "$ASSET_DIR/$f" ] || refuse "release asset $ASSET_DIR/$f is missing or empty"
done
for f in $ARCHIVES install.sh; do
    awk -v f="$f" '$2 == f || $2 == "*" f { found = 1 } END { exit !found }' "$ASSET_DIR/checksums.txt" ||
        refuse "checksums.txt has no entry for $f"
done
check_sums "$ASSET_DIR" > /dev/null || refuse "checksums.txt verification failed in $ASSET_DIR"

TMP_UNPACK=$(mktemp -d "${TMPDIR:-/tmp}/sba-unpack.XXXXXX") || cannot "run: cannot create a temporary directory"
trap 'rm -rf "$TMP_UNPACK"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP
for arc in $ARCHIVES; do
    sub="$TMP_UNPACK/$arc.d"
    mkdir -p "$sub" || cannot "run: cannot create $sub"
    tar -xzf "$ASSET_DIR/$arc" -C "$sub" || refuse "cannot unpack $ASSET_DIR/$arc"
    [ -f "$sub/cloud-agent" ] && [ ! -L "$sub/cloud-agent" ] ||
        refuse "$arc does not contain a regular cloud-agent file at its root"
    [ -x "$sub/cloud-agent" ] || refuse "cloud-agent inside $arc is not executable"
done
say "verified all 5 assets and checksums in $ASSET_DIR"

# 3. Existing releases and drafts for this tag.
RELEASES=$(gh api --paginate "repos/$REPO/releases?per_page=100" \
    --jq '.[] | [.tag_name, (.id | tostring), (if .draft then "draft" else "published" end), .html_url] | @tsv') ||
    cannot "check: cannot list the releases of $REPO (gh api failed, see above)"
MINE=$(printf '%s\n' "$RELEASES" | awk -F '\t' -v tag="$TAG" '$1 == tag')
PUBLISHED=$(printf '%s\n' "$MINE" | awk -F '\t' '$3 == "published" { print $4; exit }')
if [ -n "$PUBLISHED" ]; then
    say "Cloud Agent $TAG is already published: $PUBLISHED"
    exit 0
fi
DRAFTS=$(printf '%s\n' "$MINE" | awk -F '\t' '$3 == "draft" { print $2 " " $4 }')
if [ -n "$DRAFTS" ]; then
    echo "$NAME: refused: a draft release of $TAG exists; delete the draft release on GitHub, then re-run this job (never move or delete $TAG):" >&2
    printf '%s\n' "$DRAFTS" | while read -r id url; do
        [ -n "$id" ] || continue
        echo "  draft $id ($url)" >&2
    done
    annotate_error "a draft release of $TAG exists; delete the draft on GitHub, then re-run this job"
    exit 1
fi

# 4. Publish the GitHub release with install notes, generated notes, and all 5 assets.
NOTES=$(printf '%s\n' \
    "Install or update (macOS Apple Silicon, Linux x86_64 and ARM64; no sudo, no Rust):" \
    "" \
    "    curl -fsSL https://github.com/$REPO/releases/download/$TAG/install.sh | VERSION=$TAG sh" \
    "" \
    "It installs into ~/.local/bin and puts that folder on PATH in your shell profile; see the README.")

if ! gh release create "$TAG" -R "$REPO" --verify-tag \
    --title "Cloud Agent $TAG" \
    --notes "$NOTES" \
    --generate-notes \
    "$ASSET_DIR/cloud-agent-arm64-linux.tar.gz" \
    "$ASSET_DIR/cloud-agent-x86_64-linux.tar.gz" \
    "$ASSET_DIR/cloud-agent-macos-silicon.tar.gz" \
    "$ASSET_DIR/install.sh" \
    "$ASSET_DIR/checksums.txt"; then
    msg="gh release create failed for $TAG (see above). Re-run this job on GitHub Actions once the cause is fixed (never move or delete $TAG)."
    echo "$NAME: failed: $msg" >&2
    annotate_error "$msg"
    exit 1
fi
say "published Cloud Agent $TAG on $REPO: https://github.com/$REPO/releases/tag/$TAG"
