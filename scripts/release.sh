#!/bin/sh
# Checks, tags and publishes a Cloud Agent release on GitHub.
#
#   sh scripts/release.sh check   <commit> <origin of VERSION> [SIGN]
#   sh scripts/release.sh publish <commit> <origin of VERSION> [SIGN]
#
# The Makefile runs it: make release-check runs check; make release runs check, then
# make release-archives, then publish. <commit> is HEAD when make started (full id),
# <origin of VERSION> is make's $(origin VERSION), SIGN is make's $(SIGN): empty or 0 makes
# the tag with git tag -a, 1 with git tag -s (signed); anything else is refused.
#
# The version is [workspace.package] version in Cargo.toml (X.Y.Z); the tag is v<version>.
#
# check    Runs every check and leaves nothing behind (it only refreshes origin/main):
#          - VERSION= was not given on the make command line; SIGN is empty, 0 or 1;
#          - origin is github.com/SilvanaOne/silvana-book-agent;
#          - the version can be read and is X.Y.Z;
#          - the working tree has no uncommitted or untracked files (the archives are
#            built from it) and .git is a folder (docker/Dockerfile copies .git/);
#          - cargo metadata --locked --offline passes (the Docker builds use the lock as is);
#          - gh is logged in to github.com and may push to the repository;
#          - after git fetch origin main, HEAD is on origin/main with the same files;
#          - v<version> is not published: not on origin (git ls-remote), no local tag,
#            no GitHub release or draft (gh api, drafts included);
#          - the version is above the newest v* tag on origin.
# publish  Runs the same checks without fetching, confirms HEAD is still <commit> and the
#          five archives exist, then: git tag -a v<version> <commit> (git tag -s with SIGN=1),
#          git push origin refs/tags/v<version>, gh release create v<version> --verify-tag. A tag
#          that this run created and did not push is deleted again when it exits.
#
# Exit: 0 ok, 1 refused or failed, 2 cannot run or cannot check.

set -u

REPO=SilvanaOne/silvana-book-agent
ASSET_DIR=docker/release/github
ASSETS="$ASSET_DIR/cloud-agent-arm64-linux.tar.gz $ASSET_DIR/cloud-agent-x86_64-linux.tar.gz $ASSET_DIR/cloud-agent-macos-silicon.tar.gz $ASSET_DIR/install.sh $ASSET_DIR/checksums.txt"

say() { printf '%s\n' "$@"; }
# refuse LINE...: print the lines on stderr and exit 1.
refuse() {
	printf '%s\n' "$@" >&2
	exit 1
}
# cannot LINE...: print the lines on stderr and exit 2.
cannot() {
	printf '%s\n' "$@" >&2
	exit 2
}
# indent TEXT: TEXT with each line indented, for command output inside a message.
indent() { printf '%s\n' "$1" | sed 's/^/    /'; }
# short ID: the first 7 characters of a commit id.
short() { printf '%s\n' "$1" | cut -c1-7; }

mode=${1:-}
commit=${2:-}
version_origin=${3:-undefined}
sign=${4:-}
case $mode in
check | publish) ;;
*) cannot "Usage: sh scripts/release.sh check|publish <commit> <origin of VERSION> [SIGN] (run make release-check or make release)" ;;
esac

# ---------------------------------------------------------------- command line and tools
if [ "$version_origin" = "command line" ]; then
	refuse "Refused: VERSION= was given on the make command line, but the version comes only from Cargo.toml ([workspace.package] version)." \
		"Run it again without VERSION=: make release-check, then make release."
fi
case $sign in
'' | 0) tag_how=-a signed= ;;
1) tag_how=-s signed=", signed (git tag -s)" ;;
*) refuse "Refused: SIGN must be 0 or 1, or not given; got '$sign'. SIGN=1 signs the tag (git tag -s)." ;;
esac
for tool in git gh cargo awk sed; do
	command -v "$tool" >/dev/null 2>&1 && continue
	case $tool in
	gh) cannot "Cannot run: the GitHub CLI (gh) is not installed. Install it from https://cli.github.com/, then log in: gh auth login --hostname github.com" ;;
	cargo) cannot "Cannot run: cargo is not installed. Install Rust from https://rustup.rs/" ;;
	*) cannot "Cannot run: $tool is not installed." ;;
	esac
done

# ---------------------------------------------------------------- repository and commit
top=$(git rev-parse --show-toplevel 2>/dev/null) || cannot "Cannot run: $(pwd) is not in a git repository."
[ "$(cd "$top" && pwd -P)" = "$(pwd -P)" ] || cannot "Cannot run: run make from the top folder of the repository: cd $top"
case $commit in
'') cannot "Cannot run: make could not read HEAD (git rev-parse HEAD) when it started." ;;
*[!0-9a-f]*) cannot "Cannot run: '$commit' is not a full commit id; run make release-check or make release." ;;
esac
[ ${#commit} -eq 40 ] || [ ${#commit} -eq 64 ] ||
	cannot "Cannot run: '$commit' is not a full commit id; run make release-check or make release."
head=$(git rev-parse --verify -q HEAD) || cannot "Cannot run: git cannot read HEAD."
if [ "$head" != "$commit" ]; then
	refuse "Refused: HEAD moved from $(short "$commit") to $(short "$head") after make started, so it is not the commit that was checked and built." \
		"Run make release-check, then make release, again."
fi
sc=$(short "$commit")

url=$(git config --get remote.origin.url) ||
	cannot "Cannot run: this clone has no origin remote; releases are made from a clone of https://github.com/$REPO."
if ! printf '%s\n' "$url" | grep -Eq "(^|[/@])github\.com[:/]$REPO(\.git)?/?\$"; then
	refuse "Refused: origin is $url, not github.com/$REPO; releases are made from a clone of https://github.com/$REPO."
fi

# ---------------------------------------------------------------- version
# [workspace.package] version = "X.Y.Z", from Cargo.toml in the commit (the working tree must be clean anyway).
# version_at COMMIT: [workspace.package] version = "X.Y.Z" in COMMIT's Cargo.toml; empty if there is none.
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
notes=$(printf '%s\n' "Install or update (macOS Apple Silicon, Linux x86_64 and ARM64; no sudo, no Rust):" "" \
	"    curl -fsSL https://github.com/$REPO/releases/download/$tag/install.sh | VERSION=$tag sh" "" \
	"It installs into ~/.local/bin and puts that folder on PATH in your shell profile; see the README.")
# finish_command: the gh command that creates the release, as one line to copy.
finish_command() {
	printf "  gh release create %s -R %s --verify-tag --title 'Cloud Agent %s' --notes '%s' --generate-notes %s\n" \
		"$tag" "$REPO" "$tag" "$notes" "$ASSETS"
}

# ---------------------------------------------------------------- working tree and lock
status=$(git status --porcelain --untracked-files=all) || cannot "Cannot check: git status failed."
if [ -n "$status" ]; then
	count=$(printf '%s\n' "$status" | wc -l | tr -d ' ')
	more=
	[ "$count" -le 20 ] || more="    ... and $((count - 20)) more"
	refuse "Refused: the working tree has $count uncommitted or untracked file(s), and the archives are built from the working tree:" \
		"$(printf '%s\n' "$status" | sed -n '1,20p' | sed 's/^/    /')" ${more:+"$more"} \
		"Commit or remove them (git stash -u sets them aside), then run make release-check again."
fi
if [ ! -d .git ] || [ -L .git ]; then
	refuse "Refused: .git here is not a folder (this is a git worktree or a submodule), but docker/Dockerfile copies .git/ to stamp the commit into the binary." \
		"Run make release from a regular clone: git clone https://github.com/$REPO"
fi
if ! lock_err=$(cargo metadata --locked --offline --format-version 1 2>&1 >/dev/null); then
	case $lock_err in
	*--locked*)
		refuse "Refused: Cargo.lock does not match Cargo.toml (cargo metadata --locked --offline fails), and the Docker builds would change the lock silently." \
			"Update the lock with: cargo metadata --format-version 1 >/dev/null; then commit Cargo.lock, merge to main and run make release-check again."
		;;
	*) cannot "Cannot check the lock: cargo metadata --locked --offline failed:" "$(indent "$lock_err")" ;;
	esac
fi

# ---------------------------------------------------------------- gh
# --active: only the account gh uses; another account with a broken token must not stop the run.
if ! gh_err=$(gh auth status --active --hostname github.com 2>&1); then
	cannot "Cannot run: gh is not logged in to github.com (or GitHub cannot be reached):" "$(indent "$gh_err")" \
		"Log in with: gh auth login --hostname github.com"
fi
if ! push=$(gh api "repos/$REPO" --jq .permissions.push 2>/dev/null); then
	cannot "Cannot check: gh cannot read your permissions on $REPO:" "$(indent "$(gh api "repos/$REPO" --jq .permissions.push 2>&1)")"
fi
if [ "$push" != true ]; then
	refuse "Refused: your GitHub account cannot push to $REPO (permissions.push is ${push:-empty}), so it cannot push the tag or create the release." \
		"Log in with an account that has write access: gh auth login --hostname github.com"
fi

# ---------------------------------------------------------------- HEAD on origin/main
if [ "$mode" = check ]; then
	# --no-tags: a tag on origin must not become a local tag here.
	if ! fetch_err=$(git fetch --quiet --no-tags origin +refs/heads/main:refs/remotes/origin/main 2>&1); then
		cannot "Cannot check: git fetch origin main failed:" "$(indent "$fetch_err")"
	fi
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

# ---------------------------------------------------------------- not published yet
# remote_tag TAG: sets rt_obj (tag object), rt_peeled (its commit; only an annotated tag has one)
# and rt_commit (the commit: rt_peeled, or rt_obj for a lightweight tag) from origin's refs/tags/TAG,
# both empty if origin has no such tag. Returns 1, with git's error in rt_err, if git cannot tell.
remote_tag() {
	rt_obj=
	rt_peeled=
	rt_commit=
	rt_err=
	# Both patterns: ls-remote prints the peeled line (TAG^{}, the commit) only when asked for it.
	rt_out=$(git ls-remote --exit-code origin "refs/tags/$1" "refs/tags/$1^{}" 2>&1)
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
# releases: "<tag>\t<draft>\t<id>\t<url>" for every GitHub release and draft of the repository.
releases() {
	gh api --paginate "repos/$REPO/releases?per_page=100" \
		--jq '.[] | [.tag_name, (.draft | tostring), (.id | tostring), .html_url] | @tsv'
}
# for_tag TEXT: the lines of a releases TEXT that are for $tag.
for_tag() { printf '%s\n' "$1" | awk -F '\t' -v t="$tag" '$1 == t'; }
# draft_deletes TEXT: the command that deletes each draft in a releases TEXT.
draft_deletes() {
	printf '%s\n' "$1" | awk -F '\t' -v r="$REPO" '$2 == "true" { print "  gh api -X DELETE repos/" r "/releases/" $3 }'
}

remote_tag "$tag" ||
	cannot "Cannot check: git ls-remote origin failed, so it is unknown whether $tag is already on origin:" "$(indent "$rt_err")"
if ! all_releases=$(releases 2>/dev/null); then
	cannot "Cannot check: gh cannot list the releases of $REPO, so it is unknown whether $tag is already released:" \
		"$(indent "$(releases 2>&1 >/dev/null)")"
fi
mine=$(for_tag "$all_releases")
published=$(printf '%s\n' "$mine" | awk -F '\t' '$2 == "false" { print $4 }')

if [ -n "$rt_obj" ]; then
	if [ -n "$published" ]; then
		refuse "Refused: $tag is already published: $published" \
			"For a new release, raise [workspace.package] version in Cargo.toml, update Cargo.lock, commit and merge to main."
	fi
	# Only a tag that make release could have made gets the finishing command: annotated, on
	# main, on a commit whose Cargo.toml says this version. Any other tag is not a release.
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
			"Release the next version instead: raise [workspace.package] version in Cargo.toml, update Cargo.lock, commit and merge to main." \
			"(If you are sure nobody uses the tag, you can delete it on origin yourself first: git push origin :refs/tags/$tag)"
	fi
	if [ "$rt_commit" = "$commit" ]; then
		where="this checkout is at $sc"
	else
		where="check it out first: git checkout --detach $rt_commit"
	fi
	drafts=$(draft_deletes "$mine")
	{
		say "Refused: $tag is tagged but not released: origin has the tag (on $(short "$rt_commit")), but GitHub has no published release for it."
		[ -z "$drafts" ] || say "First delete its draft release:" "$drafts"
		say "To finish it, build the archives from $(short "$rt_commit") ($where) with: make release-archives" "Then run:"
		finish_command
	} >&2
	exit 1
fi
if [ -n "$mine" ]; then
	refuse "Refused: GitHub already has a release or a draft for $tag, but the tag is not on origin:" \
		"$(printf '%s\n' "$mine" | awk -F '\t' '{ print "  " ($2 == "true" ? "draft" : "release") " " $4 " (id " $3 ")" }')" \
		"Check it on https://github.com/$REPO/releases; to delete a leftover, run:" \
		"$(printf '%s\n' "$mine" | awk -F '\t' -v r="$REPO" '{ print "  gh api -X DELETE repos/" r "/releases/" $3 }')"
fi
if git rev-parse --verify -q "refs/tags/$tag" >/dev/null; then
	refuse "Refused: a local tag $tag exists but origin does not have it (left over from an earlier run)." \
		"Delete it with: git tag -d $tag"
fi

if ! tags=$(git ls-remote --tags --refs origin 'refs/tags/v*' 2>&1); then
	cannot "Cannot check: git ls-remote --tags origin failed:" "$(indent "$tags")"
fi
newest=$(printf '%s\n' "$tags" | awk '
	{ t = $2; sub(/^refs\/tags\/v/, "", t) }
	t ~ /^[0-9]+\.[0-9]+\.[0-9]+$/ {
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

if [ "$mode" = check ]; then
	say "Checked: version $version from Cargo.toml (newest tag on origin: ${newest:+v}${newest:-none}), $tag not tagged or released yet, clean working tree, Cargo.lock in sync, gh can push to $REPO." \
		"Ready to publish Cloud Agent $tag from $sc (on main, same files as origin/main $sm)."
	exit 0
fi

# ---------------------------------------------------------------- publish
for asset in $ASSETS; do
	[ -s "$asset" ] || refuse "Refused: $asset is missing or empty; build the archives first: make release-archives (make release does it)."
done

stage=
drop_unpushed_tag() {
	case $stage in
	tagged)
		if git tag -d "$tag" >/dev/null 2>&1; then
			say "Deleted the local tag $tag again: it was not pushed, so nothing was released." >&2
		else
			say "Could not delete the local tag $tag; delete it with: git tag -d $tag" >&2
		fi
		;;
	creating)
		say "Stopped during gh release create; $tag is on origin. See whether its release exists: gh release view $tag -R $REPO" \
			"If it does not, finish the release from this checkout with:" >&2
		finish_command >&2
		;;
	pushing)
		git tag -d "$tag" >/dev/null 2>&1
		say "Deleted the local tag $tag. Whether the push reached origin is unknown: check with git ls-remote origin refs/tags/$tag" \
			"(if origin has it, make release-check prints the command that finishes the release)." >&2
		;;
	esac
	stage=done
}
trap 'drop_unpushed_tag' EXIT
trap 'exit 1' HUP INT TERM

say "Tagging $sc as $tag$signed."
git tag "$tag_how" "$tag" -m "Release $tag" "$commit" || refuse "Failed: git tag $tag_how $tag failed (see above); nothing was published."
stage=tagged
tag_object=$(git rev-parse --verify -q "refs/tags/$tag") || refuse "Failed: the tag $tag just made cannot be read."

say "Pushing $tag to origin."
stage=pushing
if git push --no-follow-tags origin "refs/tags/$tag:refs/tags/$tag"; then
	stage=pushed
else
	# The push failed: ask origin, to tell "not pushed" from "pushed".
	if ! remote_tag "$tag"; then
		cannot "Failed: git push failed, and git ls-remote cannot tell whether origin has $tag:" "$(indent "$rt_err")"
	fi
	if [ -z "$rt_obj" ]; then
		stage=tagged
		refuse "Failed: git push did not push $tag (see the error above), so nothing was published." \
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

say "Creating the GitHub release Cloud Agent $tag."
stage=creating
# ASSETS is a list of paths without spaces, split on purpose.
# shellcheck disable=SC2086
gh release create "$tag" -R "$REPO" --verify-tag --title "Cloud Agent $tag" --notes "$notes" --generate-notes $ASSETS
create_code=$?
stage=pushed
if [ "$create_code" -ne 0 ]; then
	{
		say "Failed: $tag is tagged on origin, but gh release create failed (see above), so the release is not published."
		if left=$(releases 2>/dev/null); then
			drafts=$(draft_deletes "$(for_tag "$left")")
			[ -z "$drafts" ] || say "First delete the draft it left:" "$drafts"
		else
			say "First delete any draft of $tag on https://github.com/$REPO/releases."
		fi
		say "Then finish the release from this checkout with:"
		finish_command
	} >&2
	exit 1
fi
say "Published Cloud Agent $tag from $sc: https://github.com/$REPO/releases/tag/$tag"
