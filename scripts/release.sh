#!/bin/sh
# Checks and tags a Cloud Agent release on GitHub over Git/SSH; GitHub Actions
# (.github/workflows/release.yml) then builds the three platform archives and
# publishes the GitHub release.
#
#   sh scripts/release.sh check   <commit> <origin of VERSION> [SIGN]
#   sh scripts/release.sh publish <commit> <origin of VERSION> [SIGN]
#   sh scripts/release.sh delete  <commit> <origin of VERSION>
#
# The Makefile runs it: make release-check runs check; make release runs publish; make delete
# runs delete.
# <commit> is HEAD when make started (full id), <origin of VERSION> is make's
# $(origin VERSION), SIGN is make's $(SIGN): empty or 0 makes the tag with
# git tag -a, 1 with git tag -s (signed); anything else is refused.
#
# check and publish need git, cargo, awk and sed; delete needs git, awk, sed and curl (no gh,
# no local GitHub token). All SSH git calls in one run multiplex over a single temporary
# OpenSSH ControlMaster socket (closed on exit) so Touch ID / hardware SSH keys prompt only
# once; an idle master stays open 300 s, so answer the make delete prompt within that.
#
# The version is [workspace.package] version in Cargo.toml (X.Y.Z); the tag is v<version>.
#
# check    Runs every check and leaves only build output in target/ behind (it only refreshes
#          origin/main):
#          - VERSION= was not given on the make command line; SIGN is empty, 0 or 1;
#          - origin (and remote.origin.pushurl, when set) is github.com/SilvanaOne/silvana-book-agent;
#          - the version can be read and is X.Y.Z;
#          - the working tree has no uncommitted or untracked files, no files marked
#            assume-unchanged or skip-worktree, no ignored files in crates/, proto/,
#            examples/buy_cc/ or .cargo/, and no ignored *.rs, *.proto or *.toml files
#            outside target/ (the gates would read them, but CI's checkout lacks them); the
#            local captures may stay, since their tests skip without them;
#          - no .cargo folder or file (in any letter case), no submodule and no .gitmodules file
#            is tracked (CI would read that cargo config; its checkout fetches no submodules);
#          - cargo metadata --locked --offline passes;
#          - .github/workflows/release.yml at <commit> is the reviewed file (RELEASE_YML_BLOB):
#            its CI test job sets only CARGO_INCREMENTAL=0 and AWS_LC_SYS_USE_SYSTEM=0, and runs
#            only cargo metadata, its clippy lines and cargo test --workspace --locked (deny job: below).
#            The pin cannot see CI's floating stable toolchain, the runner image, apt's protoc or later jobs;
#          - protoc runs (the proto build scripts need it); PROTOC, when set, is a full path or a
#            bare name, and PROTOC_INCLUDE, when set, is the full path of a folder;
#          - the CI test job's gates pass on this machine's toolchain, with that env and no
#            local Rust flags: each clippy line read from the workflow, in its order, then
#            cargo test --workspace --locked;
#          - the CI deny job passes: cargo-deny 0.22.3 (advisories, sources), then crates.py check, which refuses
#            any crate version that is under 7 days old or vulnerable and missing from allowed-crates.toml;
#          - scripts/ci/keys.py lists fixed keys that scripts/ci/keys-allowed.toml does not allow; it only
#            reports, and never stops the release;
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
# delete   Once you type the tag, deletes v<version> on origin and locally unless GitHub has
#          published its release or a release run has not finished, so that a fixed commit can
#          be released as the same version.
#
# Exit: 0 ok, 1 refused or failed, 2 cannot run or cannot check.

set -u
# BSD grep reads GREP_OPTIONS, and an option such as --color=always would break the parses below.
unset GREP_OPTIONS

REPO=SilvanaOne/silvana-book-agent
REPO_RE="(^|[/@])github\.com[:/]$REPO(\.git)?/?\$"
ACTIONS_URL="https://github.com/$REPO/actions/workflows/release.yml"
# The Git (SHA-1) blob id of the reviewed .github/workflows/release.yml; check stops with exit 2
# when <commit> has another file there, and lists what to review before changing this id.
RELEASE_YML_BLOB=4fd08cd6473a44f903bf7ac6b2975eeac7037558

say() { printf '%s\n' "$@"; }
# Both end make delete's "nothing deleted yet" stage, which is reported only on an interrupt.
refuse() {
	[ "${stage:-}" != asking ] || stage=
	printf '%s\n' "$@" >&2
	exit 1
}
cannot() {
	[ "${stage:-}" != asking ] || stage=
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
check | publish) rerun="make release-check, then make release" ;;
delete) rerun="make delete" ;;
*) cannot "Usage: sh scripts/release.sh check|publish|delete <commit> <origin of VERSION> [SIGN] (run make release-check, make release or make delete)" ;;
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
origin_hint=
unsure_hint=
replaced_hint=
restore_note=
kept_note=
local_gone=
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
	asking)
		say '' "Interrupted: nothing was deleted." >&2
		;;
	deleting)
		say '' "Interrupted while deleting $tag on origin: check git ls-remote origin refs/tags/$tag and git tag -l $tag," \
			"then run make delete again if the tag is still there." ${unsure_hint:+"$unsure_hint"} >&2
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
		"Run it again without VERSION=: $rerun."
fi
case $sign in
'' | 0) sign=0 signed= ;;
1) signed=", signed (git tag -s)" ;;
*) refuse "Refused: SIGN must be 0 or 1, or not given; got '$sign'. SIGN=1 signs the tag (git tag -s)." ;;
esac
tools="git cargo awk sed"
[ "$mode" != delete ] || tools="git awk sed curl"
for tool in $tools; do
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
*[!0-9a-f]*) cannot "Cannot run: '$commit' is not a full commit id; run $rerun." ;;
esac
[ ${#commit} -eq 40 ] || [ ${#commit} -eq 64 ] ||
	cannot "Cannot run: '$commit' is not a full commit id; run $rerun."
head=$(git rev-parse --verify -q HEAD) || cannot "Cannot run: git cannot read HEAD."
if [ "$head" != "$commit" ]; then
	refuse "Refused: HEAD moved from $(short "$commit") to $(short "$head") after make started, so it is not the commit that was checked." \
		"Run $rerun again."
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
	push_flag=
	[ -z "$push_cfg" ] || push_flag="--push "
	PUSH_HINT="To push with your SSH key instead of HTTPS ($push_url), run: git remote set-url ${push_flag}origin git@github.com:$REPO.git"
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
		"Set [workspace.package] version in Cargo.toml to X.Y.Z, run make bump VERSION=X.Y.Z with the same version, commit and merge to main."
fi
tag=v$version
release_url="https://github.com/$REPO/releases/tag/$tag"

# ---------------------------------------------------------------- SSH multiplexing
SSH_DIR=$(mktemp -d /tmp/sba-rel.XXXXXX) || cannot "Cannot run: cannot create a temporary directory in /tmp."
BASE_SSH=${GIT_SSH_COMMAND:-$(git config --get core.sshCommand 2>/dev/null || true)}
[ -n "$BASE_SSH" ] || BASE_SSH=ssh
GIT_SSH_COMMAND="$BASE_SSH -o ControlMaster=auto -o ControlPath=$SSH_DIR/s-%C -o ControlPersist=300"
export GIT_SSH_COMMAND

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

describe_commit() {
	git log -1 --format='commit %h %s' "$1" 2>/dev/null || printf 'commit %s\n' "$(short "$1")"
}

# Sets rel_code to the HTTP code of GitHub's public API for the published release at URL $1.
release_code() {
	rel_code=$(curl -sS --max-time 20 -o /dev/null -w '%{http_code}' "$1")
}

# Prints a note for the HTTP codes the GitHub API uses for its rate limit.
rate_limit() {
	case $1 in
	403 | 429) printf '%s' " (probably the API rate limit)" ;;
	esac
}

# ---------------------------------------------------------------- delete mode
# Sets runs_busy to the release runs that have not finished, one "<branch>: <status>" line each.
release_runs() {
	runs_url="https://api.github.com/repos/$REPO/actions/workflows/release.yml/runs?per_page=30"
	if ! runs_out=$(curl -sS --max-time 20 -w '\n%{http_code}' "$runs_url"); then
		cannot "Cannot check the release runs: curl $runs_url failed (see above). Nothing was deleted; run make delete again later."
	fi
	runs_code=$(printf '%s\n' "$runs_out" | sed -n '$p')
	if [ "$runs_code" != 200 ] || ! printf '%s\n' "$runs_out" 2>/dev/null | grep -q '"total_count"'; then
		cannot "Cannot check the release runs: $runs_url answered HTTP $runs_code$(rate_limit "$runs_code") without a list of runs. Nothing was deleted; run make delete again later."
	fi
	runs_fields=$(printf '%s\n' "$runs_out" | grep -Eo '"(run_number|head_branch|status)"[[:space:]]*:[[:space:]]*("[^"]*"|null|[0-9]+)')
	[ $? -le 1 ] ||
		cannot "Cannot check the release runs: grep failed on the answer of $runs_url (see above). Nothing was deleted; run make delete again later."
	run_count=$(printf '%s\n' "$runs_fields" | grep '^"run_number"' | wc -l | tr -d ' ')
	status_count=$(printf '%s\n' "$runs_fields" | grep '^"status"' | wc -l | tr -d ' ')
	odd_status=$(printf '%s\n' "$runs_fields" | sed -n 's/^"status"[[:space:]]*:[[:space:]]*//p' | grep -Ev '^"[a-z_]+"$')
	if [ "$run_count" != "$status_count" ] || [ -n "$odd_status" ]; then
		cannot "Cannot check the release runs: $runs_url lists $run_count runs and $status_count statuses${odd_status:+, and a status that is not a word}. Nothing was deleted; run make delete again later."
	fi
	if [ "$run_count" = 0 ] && printf '%s\n' "$runs_out" 2>/dev/null | grep -q '"run_number"[[:space:]]*:'; then
		cannot "Cannot check the release runs: the answer of $runs_url has runs, but none could be read. Nothing was deleted; run make delete again later."
	fi
	# Each run lists its head_branch before its status.
	runs_busy=$(printf '%s\n' "$runs_fields" | awk '
		{ key = $0; sub(/^"/, "", key); sub(/".*$/, "", key); val = $0; sub(/^[^:]*:[ \t]*/, "", val); gsub(/"/, "", val) }
		key == "head_branch" { branch = val; next }
		key == "status" {
			if (val != "completed") print ((branch == "" || branch == "null") ? "unknown" : branch) ": " val
			branch = ""
		}')
}

# Refuses while a release run has not finished: until it does, it can still publish a release.
refuse_busy_runs() {
	release_runs
	[ -n "$runs_busy" ] || return 0
	own=
	if printf '%s\n' "$runs_busy" | awk -v t="$tag: " 'index($0, t) == 1 { f = 1 } END { exit !f }'; then
		own="The run for $tag can publish $tag at any moment."
	fi
	refuse "Refused: release runs have not finished ($ACTIONS_URL):" "$(indent "$runs_busy")" ${own:+"$own"} \
		"To stop a run from publishing, cancel it there; otherwise wait until it finishes. Nothing was deleted; then run make delete again."
}

if [ "$mode" = delete ]; then
	[ -t 0 ] || refuse "Refused: make delete asks you to type $tag, but its input is not a terminal. Nothing was deleted." \
		"Run make delete in a terminal."
	stage=asking
	api="https://api.github.com/repos/$REPO/releases/tags/$tag"
	if ! release_code "$api"; then
		cannot "Cannot check whether GitHub has published $tag: curl $api failed (see above). Nothing was deleted; run make delete again later."
	fi
	case $rel_code in
	404) ;;
	200)
		refuse "Refused: GitHub has published $tag ($release_url), and installs download it by that tag. Nothing was deleted." \
			"Release the next version instead: run make bump VERSION=X.Y.Z, commit and merge to main."
		;;
	*) cannot "Cannot check whether GitHub has published $tag: $api answered HTTP $rel_code$(rate_limit "$rel_code"). Nothing was deleted; run make delete again later." ;;
	esac

	remote_tag "$tag" ||
		cannot "Cannot check: git ls-remote origin failed:" "$(indent "$rt_err")" ${FETCH_HINT:+"$FETCH_HINT"} \
			"Nothing was deleted; run make delete again."
	gone_obj=$rt_obj
	gone_commit=$rt_commit
	local_obj=$(git rev-parse --verify -q "refs/tags/$tag") || local_obj=
	# A symbolic tag ref stands for another ref, which a delete through it could remove.
	sym_ref=$(git symbolic-ref -q "refs/tags/$tag" 2>&1)
	case $? in
	0)
		what=$sym_ref
		[ -n "$local_obj" ] || what="$sym_ref, which does not exist"
		refuse "Refused: the local $tag is not a tag but a symbolic ref to $what. Nothing was deleted." \
			"Remove it with git update-ref --no-deref -d refs/tags/$tag (this removes only the symbolic ref), then run make delete again."
		;;
	1) ;;
	*) cannot "Cannot check: git symbolic-ref -q refs/tags/$tag failed:" "$(indent "$sym_ref")" "Nothing was deleted." ;;
	esac
	if [ -z "$gone_obj" ] && [ -z "$local_obj" ]; then
		stage=
		say "Nothing to delete: $tag is neither on origin nor a local tag."
		exit 0
	fi
	# The 404 above means "not published" only if the same API shows origin's tag.
	if [ -n "$gone_obj" ]; then
		ref_api="https://api.github.com/repos/$REPO/git/ref/tags/$tag"
		if ! ref_out=$(curl -sS --max-time 20 -w '\n%{http_code}' "$ref_api"); then
			cannot "Cannot check whether GitHub has published $tag: curl $ref_api failed (see above). Nothing was deleted; run make delete again later."
		fi
		ref_code=$(printf '%s\n' "$ref_out" | sed -n '$p')
		if [ "$ref_code" != 200 ] || ! printf '%s\n' "$ref_out" | grep -Eq "\"sha\"[[:space:]]*:[[:space:]]*\"$gone_obj\""; then
			cannot "Cannot check whether GitHub has published $tag: $ref_api answered HTTP $ref_code$(rate_limit "$ref_code") without origin's tag object $gone_obj," \
				"so the API's answer that nothing was published cannot be trusted. Nothing was deleted; run make delete again later."
		fi
		refuse_busy_runs
		# Built before the push, so that a failed check or a Ctrl-C after it still names the way back.
		if GIT_NO_LAZY_FETCH=1 git cat-file -e "$gone_obj" 2>/dev/null; then
			restore="git push origin $gone_obj:refs/tags/$tag (pushing the tag starts its release run again)"
			origin_hint="To restore origin's tag: $restore."
			unsure_hint="If origin no longer has $tag and you want it back: $restore."
			replaced_hint="To put tag object $gone_obj back once origin's new $tag is removed: $restore."
		else
			origin_hint="This clone does not have origin's tag object $gone_obj, so it cannot restore origin's tag."
			unsure_hint=$origin_hint
			replaced_hint=$origin_hint
			restore_note="This clone does not have origin's tag object $gone_obj, so it cannot restore origin's tag once it is deleted;"
			restore_note="$restore_note to keep a way back, cancel and run git fetch origin refs/tags/$tag first."
		fi
	fi
	say "About to delete $tag (GitHub has not published it):"
	if [ -n "$gone_obj" ]; then
		say "    on origin: tag object $gone_obj, $(describe_commit "$gone_commit")"
	fi
	if [ -n "$local_obj" ]; then
		say "    locally:   tag object $local_obj, $(describe_commit "$(git rev-parse --verify -q "refs/tags/$tag^{commit}")")"
	fi
	if [ -n "$gone_obj" ] && [ -n "$local_obj" ] && [ "$gone_obj" != "$local_obj" ]; then
		say "Warning: origin's $tag and the local $tag are different tag objects (see above); both are deleted."
	fi
	say "GitHub's public API cannot see draft releases: if https://github.com/$REPO/releases shows a draft for $tag," \
		"delete it there too, or the next release run refuses to publish."
	[ -z "$restore_note" ] || say "$restore_note"
	printf 'Type %s to delete it (anything else cancels): ' "$tag"
	answer=
	read -r answer || {
		say ''
		answer=
	}
	[ "$answer" = "$tag" ] || refuse "Cancelled: nothing was deleted."
	# The prompt can wait a long time, so the local tag is read again.
	now_obj=$(git rev-parse --verify -q "refs/tags/$tag") || now_obj=
	if [ "$now_obj" != "$local_obj" ]; then
		if [ -z "$now_obj" ]; then
			what="it was deleted"
		elif [ -z "$local_obj" ]; then
			what="it was created as tag object $now_obj"
		else
			what="it is now tag object $now_obj, not $local_obj"
		fi
		refuse "Refused: the local $tag changed while you typed: $what. Nothing was deleted; run make delete again."
	fi
	[ -z "$local_obj" ] || kept_note="This command did not delete the local tag."
	if [ -n "$gone_obj" ]; then
		# A dry run logs in to each push URL of origin (Touch ID, a credential prompt) before the
		# checks below, and its lease checks that origin's tag is still the object shown above.
		dry_out=$(git_push_cmd push --dry-run --porcelain "--force-with-lease=refs/tags/$tag:$gone_obj" origin --delete "refs/tags/$tag" 2>&1)
		dry_rc=$?
		if [ "$dry_rc" -ne 0 ] || printf '%s\n' "$dry_out" | grep -q '^!'; then
			remote_tag "$tag" ||
				cannot "Cannot check: a dry run of the delete failed:" "$(indent "$dry_out")" "and git ls-remote origin failed too:" "$(indent "$rt_err")" \
					${FETCH_HINT:+"$FETCH_HINT"} "Nothing was deleted; run make delete again."
			if [ -z "$rt_obj" ]; then
				refuse "Refused: origin no longer has $tag (it was deleted while you typed). Nothing was deleted; run make delete again."
			fi
			if [ "$rt_obj" != "$gone_obj" ]; then
				refuse "Refused: origin's $tag changed while you typed: it is now tag object $rt_obj, not $gone_obj. Nothing was deleted." \
					"See who made it: git fetch origin refs/tags/$tag && git show FETCH_HEAD; run make delete again only if it should go."
			fi
			cannot "Cannot run: a dry run of the delete on origin's push URL ($push_url) failed:" "$(indent "$dry_out")" ${PUSH_HINT:+"$PUSH_HINT"} \
				"Nothing was deleted; run make delete again."
		fi
		refuse_busy_runs
	fi
	# GitHub may have published the release while the prompt waited.
	release_code "$api" ||
		cannot "Cannot check again whether GitHub has published $tag: curl $api failed (see above). Nothing was deleted; run make delete again."
	case $rel_code in
	404) ;;
	200)
		refuse "Refused: GitHub published $tag while you were typing ($release_url); nothing was deleted." \
			"Release the next version instead: run make bump VERSION=X.Y.Z, commit and merge to main."
		;;
	*) cannot "Cannot check again whether GitHub has published $tag: $api answered HTTP $rel_code$(rate_limit "$rel_code"). Nothing was deleted; run make delete again." ;;
	esac

	if [ -n "$gone_obj" ]; then
		# The lease deletes origin's tag only while it is still the object shown above.
		stage=deleting
		git_push_cmd push --quiet "--force-with-lease=refs/tags/$tag:$gone_obj" origin --delete "refs/tags/$tag"
		push_rc=$?
		[ "$push_rc" -eq 0 ] || say "git push --delete reported an error; checking origin." >&2
		remote_tag "$tag"
		rt_rc=$?
		stage=
		# git push also deletes the local tag when remote.origin.fetch maps origin's tags onto it.
		if [ -n "$local_obj" ] && ! git rev-parse --verify -q "refs/tags/$tag" >/dev/null 2>&1 &&
			{ git symbolic-ref -q "refs/tags/$tag" >/dev/null 2>&1; [ $? -eq 1 ]; }; then
			local_gone=1
			kept_note="The local tag $tag is gone: git push deletes it when remote.origin.fetch maps origin's tags onto local tags, otherwise another command deleted it; to restore it: git update-ref refs/tags/$tag $local_obj"
		fi
		if [ "$rt_rc" -ne 0 ]; then
			cannot "Cannot check: git ls-remote origin failed after the delete:" "$(indent "$rt_err")" ${FETCH_HINT:+"$FETCH_HINT"} \
				"Whether origin still has $tag is unknown. Run make delete again to finish." ${kept_note:+"$kept_note"} "$unsure_hint"
		fi
		if [ "$push_rc" -eq 0 ]; then
			if [ -n "$rt_obj" ]; then
				if [ "$rt_obj" = "$gone_obj" ]; then
					refuse "Failed: deleted origin's $tag (tag object $gone_obj), but origin has $tag again: tag object $rt_obj, created after the delete." \
						${kept_note:+"$kept_note"} "Run make delete again."
				fi
				refuse "Failed: deleted origin's $tag (tag object $gone_obj), but origin has $tag again: tag object $rt_obj, created after the delete." \
					"See who made it: git fetch origin refs/tags/$tag && git show FETCH_HEAD; run make delete again only if it should go." \
					${kept_note:+"$kept_note"} "$replaced_hint"
			fi
			say "Deleted $tag on origin." "$origin_hint"
		else
			if [ "$rt_obj" = "$gone_obj" ]; then
				refuse "Failed: origin still has $tag (see the error above); run make delete again." ${kept_note:+"$kept_note"} ${PUSH_HINT:+"$PUSH_HINT"}
			fi
			if [ -n "$rt_obj" ]; then
				refuse "Refused: origin's $tag changed while git push ran: it is now tag object $rt_obj, not $gone_obj." \
					"Whether the failed push deleted $gone_obj first is unknown." ${kept_note:+"$kept_note"} \
					"See who made it: git fetch origin refs/tags/$tag && git show FETCH_HEAD; run make delete again only if it should go." \
					"$replaced_hint"
			fi
			say "Origin no longer has $tag, although git push reported an error (see above)." "$origin_hint"
		fi
	fi
	if [ -n "$local_obj" ]; then
		stage=
		# --no-deref: a symbolic tag ref goes, not the ref it points to; the old value guards a change.
		if [ -n "$local_gone" ]; then
			say "$kept_note"
		elif del_err=$(git update-ref --no-deref -d "refs/tags/$tag" "$local_obj" 2>&1); then
			say "Deleted the local tag $tag. To restore it: git update-ref refs/tags/$tag $local_obj"
		else
			now_obj=$(git rev-parse --verify -q "refs/tags/$tag") || now_obj=
			now_sym=$(git symbolic-ref -q "refs/tags/$tag" 2>&1)
			now_sym_rc=$?
			if [ -z "$now_obj" ] && [ "$now_sym_rc" -eq 1 ]; then
				say "The local tag $tag was already gone when this command came to delete it: another command, or a fetch refspec that maps origin's tags onto local tags, removed it." \
					"To restore it: git update-ref refs/tags/$tag $local_obj"
			elif [ "$now_sym_rc" -eq 0 ]; then
				refuse "Refused: the local $tag became a symbolic ref to $now_sym before this command deleted it." \
					"Remove it with git update-ref --no-deref -d refs/tags/$tag (this removes only the symbolic ref)." \
					${origin_hint:+"$origin_hint"}
			elif [ -n "$now_obj" ] && [ "$now_obj" != "$local_obj" ]; then
				refuse "Refused: the local $tag changed before this command deleted it: it is now tag object $now_obj, not $local_obj. The local tag was kept." \
					${origin_hint:+"$origin_hint"}
			else
				cannot "Cannot run: git update-ref -d refs/tags/$tag failed:" "$(indent "$del_err")" \
					"The local tag was kept; run make delete again to finish." ${origin_hint:+"$origin_hint"}
			fi
		fi
	fi
	say "Next: merge the fixed commit to main, then run make release-check and make release."
	exit 0
fi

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
# git status does not show local edits to files marked assume-unchanged or skip-worktree; the gates would compile them.
if ! index_tags=$(git ls-files -v); then
	cannot "Cannot check: git ls-files -v failed."
fi
hidden=$(printf '%s\n' "$index_tags" | awk '
	{ t = substr($0, 1, 1); f = substr($0, 3) }
	t == "S" { print f " (skip-worktree)"; next }
	t == "s" { print f " (assume-unchanged, skip-worktree)"; next }
	t != toupper(t) { print f " (assume-unchanged)" }')
if [ -n "$hidden" ]; then
	count=$(printf '%s\n' "$hidden" | wc -l | tr -d ' ')
	more=
	[ "$count" -le 20 ] || more="    ... and $((count - 20)) more"
	refuse "Refused: $count tracked file(s) are marked assume-unchanged or skip-worktree, so git status cannot show their local edits:" \
		"$(printf '%s\n' "$hidden" | sed -n '1,20p' | sed 's/^/    /')" ${more:+"$more"} \
		"Clear the marks with git update-index --no-assume-unchanged <file> or git update-index --no-skip-worktree <file>" \
		"(for a sparse checkout: git sparse-checkout disable), then run make release-check again."
fi
# Pathspec variables of the environment would change what the patterns below match.
pathspec_git() {
	env -u GIT_LITERAL_PATHSPECS -u GIT_GLOB_PATHSPECS -u GIT_NOGLOB_PATHSPECS -u GIT_ICASE_PATHSPECS git "$@"
}
# Ignored files are not in git status either, and CI's checkout lacks them, but cargo, include_str! and the tests can read them.
# The local captures are the exception: their tests read them when present and skip without them.
if ! ignored=$(pathspec_git ls-files -o -i --exclude-standard -- crates proto examples/buy_cc ':(icase).cargo' '*.rs' '*.proto' '*.toml' ':(exclude)target' ':(exclude,glob)**/.DS_Store' \
	':(exclude,glob)crates/agent-control/tests/vectors/local/*.json' ':(exclude,glob)crates/tx-verifier/tests/fixtures/devnet-*/local/*.jsonl'); then
	cannot "Cannot check: git ls-files -o -i --exclude-standard failed."
fi
if [ -n "$ignored" ]; then
	count=$(printf '%s\n' "$ignored" | wc -l | tr -d ' ')
	more=
	[ "$count" -le 20 ] || more="    ... and $((count - 20)) more"
	refuse "Refused: $count ignored file(s) in crates/, proto/, examples/buy_cc/ or .cargo/, or *.rs, *.proto or *.toml outside target/, are here but not in CI's checkout:" \
		"$(printf '%s\n' "$ignored" | sed -n '1,20p' | sed 's/^/    /')" ${more:+"$more"} \
		"The gates would read them, so they could pass here and fail in CI." \
		"Move them out of the repository, then run make release-check again." \
		"Add one to git only if it is source that CI needs (never a .env or key file, and nothing under .cargo/)."
fi
# CI applies a tracked cargo config, while the gates replace its rustc and rustdoc flags.
if ! tracked_cargo=$(pathspec_git ls-files -- ':(glob,icase)**/.cargo' ':(glob,icase)**/.cargo/**'); then
	cannot "Cannot check: git ls-files failed."
fi
if [ -n "$tracked_cargo" ]; then
	cannot "Cannot check: the repository tracks cargo config that CI would apply:" "$(indent "$tracked_cargo")" \
		"The gates do not copy it, so they cannot check what CI runs. Remove it from git (or update scripts/release.sh to match), then run make release-check again."
fi
# CI's checkout fetches no submodules, so the gates could pass on files that CI does not have.
if ! index_entries=$(git ls-files -s); then
	cannot "Cannot check: git ls-files -s failed."
fi
submodules=$(printf '%s\n' "$index_entries" | awk -F '\t' '$1 ~ /^160000 / || $2 == ".gitmodules" { print $2 }')
if [ -n "$submodules" ]; then
	cannot "Cannot check: the repository tracks submodules or a .gitmodules file:" "$(indent "$submodules")" \
		"CI's checkout fetches no submodules, so the gates could pass on files that CI does not have." \
		"Remove them from git (or update scripts/release.sh and release.yml to match), then run make release-check again."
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

# ---------------------------------------------------------------- CI test and deny jobs: clippy gate, workspace tests, advisories
lint_packages_ok() {
	case $1 in
	'' | *[!A-Za-z0-9_\ -]*) return 1 ;;
	esac
	lp_want=flag
	lp_pairs=0
	for lp_word in $1; do
		case $lp_want:$lp_word in
		flag:-p) lp_want=name ;;
		name:-*) return 1 ;;
		name:*)
			lp_want=flag
			lp_pairs=$((lp_pairs + 1))
			;;
		*) return 1 ;;
		esac
	done
	[ "$lp_want" = flag ] && [ "$lp_pairs" -gt 0 ]
}
# The gates copy the CI test job, so release.yml at <commit> must be the reviewed file, byte for byte.
workflow=.github/workflows/release.yml
if ! yml_blob=$(git rev-parse --verify -q "$commit:$workflow"); then
	cannot "Cannot check: $workflow is missing at $sc, so the gates cannot copy the CI test job." \
		"Restore $workflow (the release run needs it too), commit, merge to main, then run make release-check again."
fi
if [ "$yml_blob" != "$RELEASE_YML_BLOB" ]; then
	cannot "Cannot check: $workflow at $sc is Git blob $yml_blob, not the reviewed file $RELEASE_YML_BLOB that the gates copy." \
		"Review the change: git diff $RELEASE_YML_BLOB $yml_blob" \
		"The gates still copy the CI test job if all of this still holds:" \
		"    - at workflow level there is no env:, and defaults: is only run: shell: bash;" \
		"    - the test job runs on ubuntu-24.04, with no container, services, defaults, strategy or matrix," \
		"      and its env is exactly AWS_LC_SYS_USE_SYSTEM: '0' and CARGO_INCREMENTAL: '0';" \
		"    - its only action is actions/checkout at a full commit SHA, with the same inputs;" \
		"    - no step writes to \$GITHUB_ENV, and \$GITHUB_PATH gets only \$HOME/.cargo/bin;" \
		"    - no step sets env:, shell: or working-directory:;" \
		"    - it installs stable Rust with clippy through rustup;" \
		"    - the test job keeps its if:, needs: and timeout-minutes:, has no continue-on-error:," \
		"      and its 'Install build dependencies' step installs the same packages;" \
		"    - its only cargo commands are cargo -vV, cargo metadata, the clippy lines and 'run: cargo test --workspace --locked';" \
		"      each clippy line is 'cargo clippy --locked <-p crate pairs> --lib --bins' or" \
		"      'cargo clippy --locked <-p crate pairs> --all-features --lib', as a one-line run: or as a line" \
		"      of a literal run: | block whose other lines are clippy lines too;" \
		"    - it runs no script from the repository;" \
		"    - the deny job installs cargo-deny 0.22.3 from its sha256-checked archive and runs only the" \
		"      cargo-deny line (deny.toml: advisories, sources) and python3 -I scripts/ci/crates.py check;" \
		"    - the release-tag job and the needs: of the publish job (release-tag, test, deny, build) are unchanged." \
		"If anything else changed, update scripts/release.sh to match first." \
		"Then set RELEASE_YML_BLOB=$yml_blob in scripts/release.sh, commit, merge to main and run make release-check again."
fi
if ! workflow_text=$(git cat-file blob "$yml_blob" 2>/dev/null); then
	cannot "Cannot check: git cannot read $workflow at $sc."
fi
# The clippy gate copies the test job's clippy lines, in their order. Each is
# 'cargo clippy --locked <-p crate pairs> --lib --bins' or 'cargo clippy --locked <-p crate pairs> --all-features --lib',
# as a one-line run: or a line of a run: | block; any other line that names cargo clippy stops the check.
clippy_lines=$(printf '%s\n' "$workflow_text" | tr -d '\r' | grep -E 'cargo[[:space:]]+clippy') || clippy_lines=
clippy_count=0
[ -z "$clippy_lines" ] || clippy_count=$(printf '%s\n' "$clippy_lines" | wc -l | tr -d ' ')
clippy_args=
clippy_bad=
cl_i=0
while [ "$cl_i" -lt "$clippy_count" ]; do
	cl_i=$((cl_i + 1))
	cl_line=$(printf '%s\n' "$clippy_lines" | sed -n "${cl_i}p" | sed -e 's/^[[:space:]]*//' -e 's/^-[[:space:]]*//' -e 's/^run:[[:space:]]*//' -e 's/[[:space:]]*$//')
	case $cl_line in
	'cargo clippy --locked '*' --lib --bins') cl_flags='--lib --bins' ;;
	'cargo clippy --locked '*' --all-features --lib') cl_flags='--all-features --lib' ;;
	*) cl_flags= ;;
	esac
	cl_pairs=${cl_line#"cargo clippy --locked "}
	cl_pairs=${cl_pairs%" $cl_flags"}
	if [ -z "$cl_flags" ] || ! lint_packages_ok "$cl_pairs"; then
		clippy_bad=$cl_line
		break
	fi
	clippy_args="$clippy_args$cl_pairs $cl_flags
"
done
if [ -n "$clippy_bad" ]; then
	cannot "Cannot check: $workflow at $sc has a clippy line that the gate cannot copy: $clippy_bad" \
		"Each clippy line must be 'cargo clippy --locked <-p crate pairs> --lib --bins' or 'cargo clippy --locked <-p crate pairs> --all-features --lib'." \
		"Update scripts/release.sh to match, then run make release-check again."
fi
if [ "$clippy_count" = 0 ]; then
	cannot "Cannot check: $workflow at $sc has no clippy line, so the clippy gate has nothing to copy." \
		"Update scripts/release.sh to match, then run make release-check again."
fi
cargo clippy --version >/dev/null 2>&1 ||
	cannot "Cannot run: cargo clippy is not installed for this toolchain; install it with: rustup component add clippy"
if ! rustc_version=$(rustc -V 2>&1); then
	cannot "Cannot run: rustc -V failed:" "$(indent "$rustc_version")"
fi
# The build scripts run PROTOC and check PROTOC_INCLUDE from their crate folder.
if [ "${PROTOC+set}" = set ]; then
	case $PROTOC in
	'') cannot "Cannot run: PROTOC is set but empty; unset PROTOC or set it to protoc's full path." ;;
	/*) ;;
	*/*) cannot "Cannot run: PROTOC=$PROTOC is a relative path, but the build scripts run it from their crate folder; give the full path or unset PROTOC." ;;
	esac
fi
if [ "${PROTOC_INCLUDE+set}" = set ]; then
	case $PROTOC_INCLUDE in
	/*)
		[ -d "$PROTOC_INCLUDE" ] ||
			cannot "Cannot run: PROTOC_INCLUDE=$PROTOC_INCLUDE is not a folder, and the build scripts stop on it; unset PROTOC_INCLUDE or set it to protoc's include folder."
		;;
	*) cannot "Cannot run: PROTOC_INCLUDE='$PROTOC_INCLUDE' is not a full path, but the build scripts check it from their crate folder; give the full path of protoc's include folder or unset PROTOC_INCLUDE." ;;
	esac
fi
protoc_cmd=${PROTOC:-protoc}
if ! protoc_out=$("$protoc_cmd" --version 2>&1); then
	cannot "Cannot run: $protoc_cmd --version failed; the orderbook-proto and tx-verifier build scripts need protoc, and CI installs protobuf-compiler:" \
		"$(indent "$protoc_out")" "Install it with: brew install protobuf${PROTOC:+ (or unset PROTOC)}, then run make release-check again."
fi
DENY_VERSION=0.22.3
deny_cmd=${CARGO_DENY:-cargo-deny}
if ! deny_out=$("$deny_cmd" --version 2>&1) || [ "$deny_out" != "cargo-deny $DENY_VERSION" ]; then
	cannot "Cannot run: $deny_cmd --version gave '$deny_out', not cargo-deny $DENY_VERSION, which the CI deny job runs." \
		"Install it with: cargo install cargo-deny --version $DENY_VERSION --locked (or set CARGO_DENY to it), then run make release-check again."
fi
if ! py_out=$(python3 -I -c 'import tomllib' 2>&1); then
	cannot "Cannot run: scripts/ci/crates.py needs python3 3.11 or newer (tomllib):" "$(indent "$py_out")"
fi
say "Toolchain: $rustc_version. CI installs the latest stable Rust; if this one is older, run rustup update stable."
say "Running the CI test job at $sc: the clippy gate, then cargo test --workspace --locked (this takes a few minutes)."
# Empty encoded flags override every rustc and rustdoc flag source (env and cargo config); other
# local cargo config and wrapper variables still apply. The two variables are the CI test job's env.
ci_cargo() {
	env -u RUSTFLAGS -u CARGO_BUILD_RUSTFLAGS -u RUSTDOCFLAGS -u CARGO_BUILD_RUSTDOCFLAGS -u CLIPPY_CONF_DIR -u CARGO_BUILD_TARGET -u RUST_TEST_THREADS \
		CARGO_ENCODED_RUSTFLAGS= CARGO_ENCODED_RUSTDOCFLAGS= CARGO_INCREMENTAL=0 AWS_LC_SYS_USE_SYSTEM=0 cargo "$@"
}
# cargo exits 101 for build, lint and test failures and some machine problems; cargo test also
# passes on a test binary's own exit code, so other codes are reported as cannot check.
machine_hint="If the output above shows a problem on this machine instead (disk full, out of memory, a missing tool), fix that and run make release-check again."
cl_i=0
while [ "$cl_i" -lt "$clippy_count" ]; do
	cl_i=$((cl_i + 1))
	cl_args=$(printf '%s' "$clippy_args" | sed -n "${cl_i}p")
	ci_cargo clippy --locked $cl_args
	gate_rc=$?
	case $gate_rc in
	0) ;;
	101)
		refuse "Refused: the clippy gate (cargo clippy --locked $cl_args) fails at $sc (see above), so the CI test job would fail and nothing would be published." \
			"Fix it, commit, merge to main, then run make release-check again." "$machine_hint"
		;;
	*)
		cannot "Cannot check: the clippy gate (cargo clippy --locked $cl_args) stopped with exit code $gate_rc on this machine (see above), which points to a problem here rather than in the code; nothing was published." \
			"Fix that, then run make release-check again."
		;;
	esac
done
ci_cargo test --workspace --locked
gate_rc=$?
case $gate_rc in
0) ;;
101)
	refuse "Refused: cargo test --workspace --locked fails at $sc (see above), so the CI test job would fail and nothing would be published." \
		"Fix it, commit, merge to main, then run make release-check again." "$machine_hint"
	;;
*)
	cannot "Cannot check: cargo test --workspace --locked stopped with exit code $gate_rc (see above), not 101: a test binary that exits with its own code, or a problem on this machine; nothing was published." \
		"Fix that, then run make release-check again."
	;;
esac
say "Running the CI deny job at $sc: cargo-deny $DENY_VERSION on advisories and sources, then scripts/ci/crates.py check."
"$deny_cmd" --log-level info --color never --config deny.toml --manifest-path Cargo.toml --all-features --locked check advisories sources
gate_rc=$?
if [ "$gate_rc" != 0 ]; then
	refuse "Refused: cargo-deny fails at $sc (see above), so the CI deny job would fail and nothing would be published." \
		"Fix it, commit, merge to main, then run make release-check again." \
		"If the output above shows a problem on this machine instead (no network for the advisory database), fix that and run make release-check again."
fi
python3 -I scripts/ci/crates.py check scripts/ci/allowed-crates.toml deny.toml:Cargo.toml
gate_rc=$?
case $gate_rc in
0) ;;
1)
	refuse "Refused: the dependency graph at $sc has a crate version that is under 7 days old or vulnerable and not allowed (see above), so the CI deny job would fail and nothing would be published." \
		"Run make update, or make allow for that version, then commit, merge to main and run make release-check again."
	;;
*)
	cannot "Cannot check: scripts/ci/crates.py stopped with exit code $gate_rc (see above); nothing was published." \
		"Fix that, then run make release-check again."
	;;
esac
# The key scan only reports: its findings and exit code never stop the release.
say "Scanning $sc for keys (scripts/ci/keys.py, report only)."
python3 -I scripts/ci/keys.py
keys_rc=$?
[ "$keys_rc" = 0 ] || say "The key scan stopped with exit code $keys_rc (see above); it only reports, so the checks go on."
after=$(git status --porcelain --untracked-files=all) || cannot "Cannot check: git status failed."
head_after=$(git rev-parse --verify -q HEAD) || head_after=
if [ -n "$after" ] || [ "$head_after" != "$commit" ]; then
	moved=
	if [ -z "$head_after" ]; then
		moved="HEAD was $sc; git cannot read it now."
	elif [ "$head_after" != "$commit" ]; then
		moved="HEAD moved from $sc to $(short "$head_after")."
	fi
	changed=
	next="Run make release-check again."
	if [ -n "$after" ]; then
		changed=$(indent "$after")
		next="Undo the changes listed above, then run make release-check again."
	fi
	refuse "Refused: HEAD or the working tree changed while the gates ran, so they did not check $sc." \
		${moved:+"$moved"} ${changed:+"git status now shows:"} ${changed:+"$changed"} "$next"
fi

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
			"Release the next version instead: run make bump VERSION=X.Y.Z, commit and merge to main."
	fi
	refuse "Refused: $tag is already tagged on origin (on $(short "$rt_commit"))." \
		"Its GitHub Actions release run builds the archives and publishes $release_url (see $ACTIONS_URL to inspect or re-run failed jobs)." \
		"If that run failed before publishing and $tag should name a fixed commit, make delete removes the tag first." \
		"For a new release, run make bump VERSION=X.Y.Z, commit and merge to main."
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
			"Run make bump VERSION=X.Y.Z with a version above $newest, commit and merge to main."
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
	say "Checked: version $version from Cargo.toml (newest tag on origin: ${newest:+v}${newest:-none}), $tag not on origin, clean working tree, Cargo.lock in sync, clippy gate, workspace tests and the deny job (no fresh or vulnerable crate beyond the allowed ones) pass, SSH push access verified." \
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
