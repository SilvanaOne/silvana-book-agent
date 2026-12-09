#!/bin/sh
# Checks and tags a Cloud Agent release on GitHub over Git/SSH; GitHub Actions
# (.github/workflows/release.yml) then builds the three platform archives and
# publishes the GitHub release.
#
#   sh scripts/release.sh check   <commit> <origin of VERSION> [SIGN]
#   sh scripts/release.sh publish <commit> <origin of VERSION> [SIGN]
#
# The Makefile runs it: make release-check runs check; make release runs publish.
# <commit> is HEAD when make started (full id), <origin of VERSION> is make's
# $(origin VERSION), SIGN is make's $(SIGN): empty or 0 makes the tag with
# git tag -a, 1 with git tag -s (signed); anything else is refused.
#
# Needs only git, cargo, awk and sed (no gh, no local GitHub token). All SSH
# git calls in one run multiplex over a single temporary OpenSSH ControlMaster
# socket (closed on exit) so Touch ID / hardware SSH keys prompt only once.
#
# The version is [workspace.package] version in Cargo.toml (X.Y.Z); the tag is v<version>.
#
# check    Runs every check and leaves nothing behind (it only refreshes origin/main):
#          - VERSION= was not given on the make command line; SIGN is empty, 0 or 1;
#          - origin (and remote.origin.pushurl, when set) is github.com/SilvanaOne/silvana-book-agent;
#          - the version can be read and is X.Y.Z;
#          - the working tree has no uncommitted or untracked files;
#          - cargo metadata --locked --offline passes;
#          - after git fetch origin main, HEAD is on origin/main with the same files;
#          - v<version> is not on origin (git ls-remote), is not a local tag, and
#            is above the newest vX.Y.Z tag on origin;
#          - the candidate annotated tag passes scripts/ci/release-tag.sh;
#          - git push --dry-run verifies SSH push access to origin, then deletes
#            the temporary local tag.
# publish  Runs the same checks, tags <commit> with git tag -a v<version>
#          (git tag -s with SIGN=1), pushes refs/tags/v<version> to origin, and
#          confirms with git ls-remote that origin has the tag. A tag that this
#          run created and did not push is deleted again when it exits.
#
# Exit: 0 ok, 1 refused or failed, 2 cannot run or cannot check.

set -u

REPO=SilvanaOne/silvana-book-agent
REPO_RE="(^|[/@])github\.com[:/]$REPO(\.git)?/?\$"
ACTIONS_URL="https://github.com/$REPO/actions/workflows/release.yml"

say() { printf '%s\n' "$@"; }
refuse() {
	printf '%s\n' "$@" >&2
	exit 1
}
cannot() {
	printf '%s\n' "$@" >&2
	exit 2
}
indent() { printf '%s\n' "$1" | sed 's/^/    /'; }
short() { printf '%s\n' "$1" | cut -c1-7; }

mode=${1:-}
commit=${2:-}
version_origin=${3:-undefined}
sign=${4:-}
case $mode in
check | publish) ;;
*) cannot "Usage: sh scripts/release.sh check|publish <commit> <origin of VERSION> [SIGN] (run make release-check or make release)" ;;
esac

FETCH_IS_HTTPS=0
PUSH_IS_HTTPS=0
FETCH_HINT=
PUSH_HINT=
git_fetch_cmd() {
	if [ "$FETCH_IS_HTTPS" = 1 ]; then
		GIT_TERMINAL_PROMPT=0 git "$@"
	else
		git "$@"
	fi
}
git_push_cmd() {
	if [ "$PUSH_IS_HTTPS" = 1 ]; then
		GIT_TERMINAL_PROMPT=0 git "$@"
	else
		git "$@"
	fi
}

tag=
stage=
SSH_DIR=
BASE_SSH=ssh
cleanup_tag() {
	case $stage in
	tagged)
		if git tag -d "$tag" >/dev/null 2>&1; then
			if [ "$mode" = publish ]; then
				say "Deleted the local tag $tag again: it was not pushed, so nothing was released." >&2
			fi
		else
			say "Could not delete the local tag $tag; delete it with: git tag -d $tag" >&2
		fi
		;;
	pushing)
		git tag -d "$tag" >/dev/null 2>&1
		say "Deleted the local tag $tag. Whether the push reached origin is unknown: check with git ls-remote origin refs/tags/$tag" \
			"(if origin has it, CI publishes https://github.com/$REPO/releases/tag/$tag — see $ACTIONS_URL)." >&2
		;;
	esac
	stage=done
}
cleanup_ssh() {
	if [ -n "$SSH_DIR" ] && [ -d "$SSH_DIR" ]; then
		for sock in "$SSH_DIR"/s-*; do
			[ -S "$sock" ] || continue
			sh -c "$BASE_SSH -O exit -o ControlPath=\"\$1\" dummy" sh "$sock" >/dev/null 2>&1 || true
		done
		rm -rf "$SSH_DIR"
	fi
}
cleanup() {
	cleanup_tag
	cleanup_ssh
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

# ---------------------------------------------------------------- command line and tools
if [ "$version_origin" = "command line" ]; then
	refuse "Refused: VERSION= was given on the make command line, but the version comes only from Cargo.toml ([workspace.package] version)." \
		"Run it again without VERSION=: make release-check, then make release."
fi
case $sign in
'' | 0) sign=0 signed= ;;
1) signed=", signed (git tag -s)" ;;
*) refuse "Refused: SIGN must be 0 or 1, or not given; got '$sign'. SIGN=1 signs the tag (git tag -s)." ;;
esac
for tool in git cargo awk sed; do
	command -v "$tool" >/dev/null 2>&1 && continue
	case $tool in
	cargo) cannot "Cannot run: cargo is not installed. Install Rust from https://rustup.rs/" ;;
	*) cannot "Cannot run: $tool is not installed." ;;
	esac
done

# ---------------------------------------------------------------- repository and commit
top=$(git rev-parse --show-toplevel 2>/dev/null) || cannot "Cannot run: $(pwd) is not in a git repository."
[ "$(cd "$top" && pwd -P)" = "$(pwd -P)" ] || cannot "Cannot run: run make from the top folder of the repository: cd $top"
HERE=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P) || cannot "Cannot run: cannot find scripts/."
case $commit in
'') cannot "Cannot run: make could not read HEAD (git rev-parse HEAD) when it started." ;;
*[!0-9a-f]*) cannot "Cannot run: '$commit' is not a full commit id; run make release-check or make release." ;;
esac
[ ${#commit} -eq 40 ] || [ ${#commit} -eq 64 ] ||
	cannot "Cannot run: '$commit' is not a full commit id; run make release-check or make release."
head=$(git rev-parse --verify -q HEAD) || cannot "Cannot run: git cannot read HEAD."
if [ "$head" != "$commit" ]; then
	refuse "Refused: HEAD moved from $(short "$commit") to $(short "$head") after make started, so it is not the commit that was checked." \
		"Run make release-check, then make release, again."
fi
sc=$(short "$commit")

url=$(git config --get remote.origin.url) ||
	cannot "Cannot run: this clone has no origin remote; releases are made from a clone of https://github.com/$REPO."
if ! printf '%s\n' "$url" | grep -Eq "$REPO_RE"; then
	refuse "Refused: origin is $url, not github.com/$REPO; releases are made from a clone of https://github.com/$REPO."
fi
if push_cfg=$(git config --get remote.origin.pushurl); then
	if ! printf '%s\n' "$push_cfg" | grep -Eq "$REPO_RE"; then
		refuse "Refused: origin pushurl is $push_cfg, not github.com/$REPO; releases are made from a clone of https://github.com/$REPO."
	fi
fi
fetch_url=$(git remote get-url origin 2>/dev/null || printf '%s\n' "$url")
push_url=$(git remote get-url --push origin 2>/dev/null || printf '%s\n' "$url")
case $fetch_url in
https://*)
	FETCH_IS_HTTPS=1
	FETCH_HINT="To use your SSH key instead of HTTPS ($fetch_url), run: git remote set-url origin git@github.com:$REPO.git"
	;;
esac
case $push_url in
https://*)
	PUSH_IS_HTTPS=1
	PUSH_HINT="To push with your SSH key instead of HTTPS ($push_url), run: git remote set-url origin git@github.com:$REPO.git"
	;;
esac

# ---------------------------------------------------------------- version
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
version=$(version_at "$commit")
if [ -z "$version" ]; then
	cannot "Cannot run: cannot read the version: Cargo.toml at $sc has no [workspace.package] version = \"X.Y.Z\"."
fi
if ! printf '%s\n' "$version" | grep -Eq '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'; then
	refuse "Refused: the version in Cargo.toml is \"$version\"; a release needs X.Y.Z (digits only, no v prefix, no suffix)." \
		"Set [workspace.package] version in Cargo.toml, update Cargo.lock (cargo metadata --format-version 1 >/dev/null), commit and merge to main."
fi
tag=v$version
release_url="https://github.com/$REPO/releases/tag/$tag"

# ---------------------------------------------------------------- working tree and lock
status=$(git status --porcelain --untracked-files=all) || cannot "Cannot check: git status failed."
if [ -n "$status" ]; then
	count=$(printf '%s\n' "$status" | wc -l | tr -d ' ')
	more=
	[ "$count" -le 20 ] || more="    ... and $((count - 20)) more"
	refuse "Refused: the working tree has $count uncommitted or untracked file(s):" \
		"$(printf '%s\n' "$status" | sed -n '1,20p' | sed 's/^/    /')" ${more:+"$more"} \
		"Commit or remove them (git stash -u sets them aside), then run make release-check again."
fi
if ! lock_err=$(cargo metadata --locked --offline --format-version 1 2>&1 >/dev/null); then
	case $lock_err in
	*--locked*)
		refuse "Refused: Cargo.lock does not match Cargo.toml (cargo metadata --locked --offline fails), so CI --locked builds would fail." \
			"Update the lock with: cargo metadata --format-version 1 >/dev/null; then commit Cargo.lock, merge to main and run make release-check again."
		;;
	*) cannot "Cannot check the lock: cargo metadata --locked --offline failed:" "$(indent "$lock_err")" ;;
	esac
fi

# ---------------------------------------------------------------- SSH multiplexing
SSH_DIR=$(mktemp -d /tmp/sba-rel.XXXXXX) || cannot "Cannot run: cannot create a temporary directory in /tmp."
BASE_SSH=${GIT_SSH_COMMAND:-$(git config --get core.sshCommand 2>/dev/null || true)}
[ -n "$BASE_SSH" ] || BASE_SSH=ssh
GIT_SSH_COMMAND="$BASE_SSH -o ControlMaster=auto -o ControlPath=$SSH_DIR/s-%C -o ControlPersist=60"
export GIT_SSH_COMMAND

# ---------------------------------------------------------------- HEAD on origin/main
if ! fetch_err=$(git_fetch_cmd fetch --quiet --no-tags origin +refs/heads/main:refs/remotes/origin/main 2>&1); then
	cannot "Cannot check: git fetch origin main failed:" "$(indent "$fetch_err")" ${FETCH_HINT:+"$FETCH_HINT"}
fi
main=$(git rev-parse --verify -q 'refs/remotes/origin/main^{commit}') ||
	cannot "Cannot check: origin/main is not known here; run: git fetch origin main"
sm=$(short "$main")
git merge-base --is-ancestor "$commit" "$main"
case $? in
0) ;;
1)
	refuse "Refused: HEAD $sc is not on origin/main ($sm), so the release would contain code that main does not have." \
		"Merge it into main first (pull request), then run make release-check again from this commit."
	;;
*) cannot "Cannot check: git merge-base --is-ancestor $sc origin/main failed." ;;
esac
if [ "$(git rev-parse "$commit^{tree}")" != "$(git rev-parse "$main^{tree}")" ]; then
	refuse "Refused: HEAD $sc is on origin/main, but its files differ from origin/main $sm (main has newer changes)." \
		"Release what main has: git merge --ff-only origin/main (or git checkout main), then run make release-check again."
fi

# ---------------------------------------------------------------- not on origin yet
remote_tag() {
	rt_obj=
	rt_peeled=
	rt_commit=
	rt_err=
	rt_out=$(git_fetch_cmd ls-remote --exit-code origin "refs/tags/$1" "refs/tags/$1^{}" 2>&1)
	case $? in
	0) ;;
	2) return 0 ;;
	*)
		rt_err=$rt_out
		return 1
		;;
	esac
	rt_obj=$(printf '%s\n' "$rt_out" | awk -v r="refs/tags/$1" '$2 == r { print $1; exit }')
	rt_peeled=$(printf '%s\n' "$rt_out" | awk -v r="refs/tags/$1^{}" '$2 == r { print $1; exit }')
	rt_commit=${rt_peeled:-$rt_obj}
	return 0
}

if ! all_tags=$(git_fetch_cmd ls-remote --tags origin 'refs/tags/v*' 2>&1); then
	cannot "Cannot check: git ls-remote --tags origin failed:" "$(indent "$all_tags")" ${FETCH_HINT:+"$FETCH_HINT"}
fi
rt_obj=$(printf '%s\n' "$all_tags" | awk -v r="refs/tags/$tag" '$2 == r { print $1; exit }')
rt_peeled=$(printf '%s\n' "$all_tags" | awk -v r="refs/tags/$tag^{}" '$2 == r { print $1; exit }')
rt_commit=${rt_peeled:-$rt_obj}

if [ -n "$rt_obj" ]; then
	wrong=
	if [ -z "$rt_peeled" ]; then
		wrong="it is a lightweight tag, and release tags are annotated"
	elif ! git merge-base --is-ancestor "$rt_commit" "$main" 2>/dev/null; then
		wrong="it tags $(short "$rt_commit"), which is not on origin/main ($sm)"
	else
		tagged_version=$(version_at "$rt_commit")
		[ "$tagged_version" = "$version" ] ||
			wrong="it tags $(short "$rt_commit"), whose Cargo.toml says ${tagged_version:-no version}, not $version"
	fi
	if [ -n "$wrong" ]; then
		refuse "Refused: $tag is on origin, but it is not a release tag: $wrong. Nothing was changed." \
			"Release the next version instead: raise [workspace.package] version in Cargo.toml, update Cargo.lock, commit and merge to main."
	fi
	refuse "Refused: $tag is already tagged on origin (on $(short "$rt_commit"))." \
		"Its GitHub Actions release run builds the archives and publishes $release_url (see $ACTIONS_URL to inspect or re-run failed jobs)." \
		"For a new release, raise [workspace.package] version in Cargo.toml, update Cargo.lock, commit and merge to main."
fi
if git rev-parse --verify -q "refs/tags/$tag" >/dev/null; then
	refuse "Refused: a local tag $tag exists but origin does not have it (left over from an earlier run)." \
		"Delete it with: git tag -d $tag"
fi

newest=$(printf '%s\n' "$all_tags" | awk '
	{ t = $2; sub(/^refs\/tags\/v/, "", t) }
	t ~ /^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$/ {
		split(t, p, ".")
		if (!have || p[1] + 0 > a || (p[1] + 0 == a && (p[2] + 0 > b || (p[2] + 0 == b && p[3] + 0 > c)))) {
			a = p[1] + 0; b = p[2] + 0; c = p[3] + 0; have = 1; best = t
		}
	}
	END { if (have) print best }')
if [ -n "$newest" ]; then
	above=$(awk -v x="$version" -v y="$newest" 'BEGIN {
		split(x, p, "."); split(y, q, ".")
		for (i = 1; i <= 3; i++) { if (p[i] + 0 > q[i] + 0) { print 1; exit } if (p[i] + 0 < q[i] + 0) { print 0; exit } }
		print 0 }')
	if [ "$above" != 1 ]; then
		refuse "Refused: Cargo.toml says $version, which is not above the newest tag on origin, v$newest." \
			"Raise [workspace.package] version in Cargo.toml above $newest, update Cargo.lock, commit and merge to main."
	fi
fi

# ---------------------------------------------------------------- tag and release-tag.sh
if [ "$mode" = publish ]; then
	say "Tagging $sc as $tag$signed."
fi
if [ "$sign" = 1 ]; then
	git tag -s "$tag" -m "Release $tag" "$commit"
	tag_rc=$?
elif [ "$mode" = check ]; then
	git -c tag.gpgSign=false tag -a "$tag" -m "Release $tag" "$commit"
	tag_rc=$?
else
	git tag -a "$tag" -m "Release $tag" "$commit"
	tag_rc=$?
fi
if [ "$tag_rc" -ne 0 ]; then
	cannot "Cannot run: git tag $tag failed (see above); nothing was published."
fi
stage=tagged
tag_object=$(git rev-parse --verify -q "refs/tags/$tag") || cannot "Cannot run: the tag $tag just made cannot be read."
sh "$HERE/ci/release-tag.sh" "$tag" "$commit"
case $? in
0) ;;
1) refuse "Refused: the tag $tag does not pass scripts/ci/release-tag.sh (see above)." ;;
*) cannot "Cannot check: scripts/ci/release-tag.sh could not check $tag (see above)." ;;
esac

# ---------------------------------------------------------------- check mode
if [ "$mode" = check ]; then
	if ! dry_err=$(git_push_cmd push --dry-run --quiet origin "refs/tags/$tag:refs/tags/$tag" 2>&1); then
		cannot "Cannot check: git push --dry-run origin refs/tags/$tag failed:" "$(indent "$dry_err")" ${PUSH_HINT:+"$PUSH_HINT"}
	fi
	git tag -d "$tag" >/dev/null 2>&1 || cannot "Cannot run: could not delete temporary local tag $tag; delete it with: git tag -d $tag"
	stage=done
	say "Checked: version $version from Cargo.toml (newest tag on origin: ${newest:+v}${newest:-none}), $tag not on origin, clean working tree, Cargo.lock in sync, SSH push access verified." \
		"Ready to push $tag from $sc (on main, same files as origin/main $sm); make release tags and pushes it, and CI builds and publishes Cloud Agent $tag."
	exit 0
fi

# ---------------------------------------------------------------- publish mode
remote_tag "$tag" ||
	cannot "Cannot check: git ls-remote origin failed right before pushing:" "$(indent "$rt_err")" ${FETCH_HINT:+"$FETCH_HINT"}
if [ -n "$rt_obj" ]; then
	refuse "Refused: $tag appeared on origin while this ran; nothing was pushed. Run make release-check to see where it stands."
fi

say "Pushing $tag to origin."
stage=pushing
if git_push_cmd push --no-follow-tags origin "refs/tags/$tag:refs/tags/$tag"; then
	stage=pushed
else
	if ! remote_tag "$tag"; then
		cannot "Failed: git push failed, and git ls-remote cannot tell whether origin has $tag:" "$(indent "$rt_err")" ${FETCH_HINT:+"$FETCH_HINT"}
	fi
	if [ -z "$rt_obj" ]; then
		stage=tagged
		refuse "Failed: git push did not push $tag (see the error above), so nothing was published." \
			${PUSH_HINT:+"$PUSH_HINT"} \
			"Fix the push problem, then run make release again."
	fi
	if [ "$rt_obj" != "$tag_object" ]; then
		stage=tagged
		refuse "Failed: origin has a different $tag (tag object $rt_obj), not the one this run made; nothing was published." \
			"See who made it: git fetch origin refs/tags/$tag && git show FETCH_HEAD"
	fi
	stage=pushed
	say "git push reported an error, but origin has the tag $tag; continuing."
fi

say "Pushed $tag from $sc to origin; GitHub Actions will build the archives and publish Cloud Agent $tag: $release_url ($ACTIONS_URL)"
