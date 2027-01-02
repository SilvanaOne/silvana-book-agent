#!/bin/sh
# Checks and tags a Cloud Agent release on GitHub over Git/SSH; GitHub Actions
# (.github/workflows/release.yml) then builds the three platform archives and
# publishes the GitHub release.
#
#   sh scripts/release.sh check   <commit> <origin of VERSION>
#   sh scripts/release.sh publish <commit> <origin of VERSION>
#   sh scripts/release.sh delete  <commit> <origin of VERSION>
#
# The Makefile runs it: make release-check runs check; make release runs publish; make delete
# runs delete.
# <commit> is HEAD when make started (full id), <origin of VERSION> is make's $(origin VERSION).
#
# check and publish need git, awk, sed and what make check needs (cargo, protoc, python3 3.11);
# delete needs git, awk, sed and curl (no gh, no local GitHub token). The SSH git calls of one run share
# one connection through a temporary OpenSSH ControlMaster socket, so Touch ID / hardware SSH keys prompt
# only once. It is closed on exit, and before the checks, because they run the repository's code.
#
# Before a step that may ask for Touch ID, check and publish say what it is for and wait for a key, without
# a time limit. After a missed touch they wait for a key again and repeat only that step.
#
# The version is [workspace.package] version in Cargo.toml (X.Y.Z); the tag is v<version>.
#
# check    Runs every check and leaves only build output in target/ behind, and in the git folder
#          the file release-checked (it only refreshes origin/main). The quick checks come first,
#          then the test push, which needs you, then make check, which does not:
#          - VERSION= was not given on the make command line;
#          - origin (and remote.origin.pushurl, when set) is github.com/SilvanaOne/silvana-book-agent;
#          - the version can be read and is X.Y.Z;
#          - the working tree has no uncommitted or untracked files, no files marked
#            assume-unchanged or skip-worktree, no ignored files in crates/, proto/,
#            examples/buy_cc/ or .cargo/, and no ignored *.rs, *.proto or *.toml files
#            outside target/ and tools/*/target/ (the gates would read them, but CI's checkout lacks them); the
#            local captures may stay, since their tests skip without them;
#          - no .cargo folder or file (in any letter case), no submodule and no .gitmodules file
#            is tracked (CI would read that cargo config; its checkout fetches no submodules);
#          - cargo metadata --locked --offline passes;
#          - .github/workflows/release.yml at <commit> is the reviewed file (RELEASE_YML_BLOB);
#          - after git fetch origin main, HEAD is on origin/main with the same files;
#          - v<version> is not on origin (git ls-remote), is not a local tag, and
#            is above the newest vX.Y.Z tag on origin;
#          - git push --dry-run verifies SSH push access to origin (left out without a terminal);
#          - make check passes: every step of ci.yml, which release.yml calls before it builds and
#            publishes (ci/repo.toml says which), with the Rust version of rust-toolchain.toml;
#            release-checked then names the commit and the time;
#          - a temporary annotated tag passes scripts/ci/release-tag.sh, and is deleted again.
# publish  Needs a terminal. Runs the same checks without the test push, and leaves make check out when
#          release-checked says that it passed on this commit in the last 24 hours: release.yml runs it
#          on the tag in any case. Then it checks the packages once more (new advisories, yanked crates),
#          tags <commit> with git tag -s v<version> (signed: release.yml stops at another tag), pushes
#          refs/tags/v<version> to origin, and when git reports an error, asks with git ls-remote whether
#          origin has the tag. A tag that this run created and did not push is deleted again when it exits.
# delete   Once you type the tag, deletes v<version> on origin and locally unless GitHub has
#          published its release or a release run has not finished. Where a rule on GitHub keeps
#          release tags, it fails: then release the next version (make bump).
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
RELEASE_YML_BLOB=924cc0155391dbf491e0e9fc0703843222f62fba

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
case $mode in
check | publish) rerun="make release-check, then make release" ;;
delete) rerun="make delete" ;;
*) cannot "Usage: sh scripts/release.sh check|publish|delete <commit> <origin of VERSION> (run make release-check, make release or make delete)" ;;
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
TTY_WAS=
cleanup_tag() {
	case $stage in
	tagged)
		if ! git rev-parse --verify -q "refs/tags/$tag" >/dev/null 2>&1; then
			: # stopped before git made the tag
		elif git tag -d "$tag" >/dev/null 2>&1; then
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
	stage="done"
}
# close_masters: ends this run's SSH connections and removes their sockets, so that no process can open a session through them.
close_masters() {
	[ -n "$SSH_DIR" ] && [ -d "$SSH_DIR" ] || return 0
	for sock in "$SSH_DIR"/s-*; do
		[ -S "$sock" ] || continue
		sh -c "$BASE_SSH -O exit -o ControlPath=\"\$1\" dummy" sh "$sock" >/dev/null 2>&1 || true
		rm -f "$sock"
	done
}
cleanup_ssh() {
	close_masters
	[ -z "$SSH_DIR" ] || rm -rf "$SSH_DIR"
}
cleanup() {
	[ -z "$TTY_WAS" ] || stty "$TTY_WAS"
	cleanup_tag
	cleanup_ssh
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

# ready: rings the bell and waits for one key, without a time limit. What was typed before it asks does not count.
ready() {
	TTY_WAS=$(stty -g) || cannot '' "Cannot run: stty cannot read the settings of this terminal."
	# With min 0 time 0 a read never waits, so cat ends when it has thrown away what was typed.
	stty -icanon -echo min 0 time 0 && cat >/dev/null && stty time 10 || cannot '' "Cannot run: cannot wait for a key in this terminal."
	printf '\a%s ' "Press any key when you are ready (Ctrl-C stops):"
	# The first read gives up after a second (time 10), so that a Ctrl-C right after the question, before head runs, is not
	# held back until a key comes. The second one waits without a limit, and ends when the terminal is gone.
	pressed=$(head -c 1 | wc -c | tr -d ' ')
	[ "$pressed" != 0 ] || { stty min 1 time 0 && pressed=$(head -c 1 | wc -c | tr -d ' '); }
	# The arrow keys and others send more than one character.
	stty min 0 time 0 && cat >/dev/null
	stty "$TTY_WAS"
	TTY_WAS=
	say ''
	[ "$pressed" = 1 ] || cannot "Cannot run: this terminal gave no key."
}

# ---------------------------------------------------------------- command line and tools
if [ "$version_origin" = "command line" ]; then
	refuse "Refused: VERSION= was given on the make command line, but the version comes only from Cargo.toml ([workspace.package] version)." \
		"Run it again without VERSION=: $rerun."
fi
tools="git cargo awk sed"
[ "$mode" != delete ] || tools="git awk sed curl"
for tool in $tools; do
	command -v "$tool" >/dev/null 2>&1 && continue
	case $tool in
	cargo) cannot "Cannot run: cargo is not installed. Install Rust from https://rustup.rs/" ;;
	*) cannot "Cannot run: $tool is not installed." ;;
	esac
done

if [ "$mode" = publish ] && ! [ -t 0 ]; then
	refuse "Refused: make release waits for a key before it signs and pushes the tag, but its input is not a terminal. Run it in a terminal."
fi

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
ORIG_SSH_SET=${GIT_SSH_COMMAND+set}
ORIG_SSH=${GIT_SSH_COMMAND-}
SSH_DIR=$(mktemp -d /tmp/sba-rel.XXXXXX) || cannot "Cannot run: cannot create a temporary directory in /tmp."
BASE_SSH=${GIT_SSH_COMMAND:-$(git config --get core.sshCommand 2>/dev/null || true)}
[ -n "$BASE_SSH" ] || BASE_SSH=ssh
GIT_SSH_COMMAND="$BASE_SSH -o ControlMaster=auto -o ControlPath=$SSH_DIR/s-%C -o ControlPersist=300"
export GIT_SSH_COMMAND

# as_caller <command>...: runs the repository's code. No SSH connection of this run is open meanwhile, and the
# code gets the caller's own GIT_SSH_COMMAND, without this run's ControlPath.
as_caller() {
	close_masters
	(
		if [ "$ORIG_SSH_SET" = set ]; then
			GIT_SSH_COMMAND=$ORIG_SSH
		else
			unset GIT_SSH_COMMAND
		fi
		"$@"
	)
}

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
		say "Git logs in to GitHub now to delete the tag there. An SSH key may ask for Touch ID, once."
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
				refuse "Failed: origin still has $tag (see the error above)." \
					"If a rule on GitHub keeps release tags, release the next version instead: make bump VERSION=X.Y.Z, commit and merge to main. Else run make delete again." \
					${kept_note:+"$kept_note"} ${PUSH_HINT:+"$PUSH_HINT"}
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
if ! ignored=$(pathspec_git ls-files -o -i --exclude-standard -- crates proto examples/buy_cc ':(icase).cargo' '*.rs' '*.proto' '*.toml' ':(exclude)target' ':(exclude,glob)tools/**/target/**' ':(exclude,glob)**/.DS_Store' \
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

# ---------------------------------------------------------------- release.yml
workflow=.github/workflows/release.yml
if ! yml_blob=$(git rev-parse --verify -q "$commit:$workflow"); then
	cannot "Cannot check: $workflow is missing at $sc, and the release run needs it." \
		"Restore $workflow, commit, merge to main, then run make release-check again."
fi
if [ "$yml_blob" != "$RELEASE_YML_BLOB" ]; then
	cannot "Cannot check: $workflow at $sc is Git blob $yml_blob, not the reviewed file $RELEASE_YML_BLOB." \
		"Review the change: git diff $RELEASE_YML_BLOB $yml_blob" \
		"It is good if all of this still holds:" \
		"    - release-tag stops at a tag whose signature GitHub does not show as verified;" \
		"    - the job ci calls ./.github/workflows/ci.yml, and build and publish wait for release-tag and ci;" \
		"    - publish waits for build too, is the only job with a write permission, and builds nothing;" \
		"    - the three native builds use --locked and the Rust version of rust-toolchain.toml;" \
		"    - publish runs scripts/ci/release-publish.sh with checksums.txt for the four files." \
		"Then set RELEASE_YML_BLOB=$yml_blob in scripts/release.sh, commit, merge to main and run make release-check again."
fi

# ---------------------------------------------------------------- HEAD on origin/main
[ "$FETCH_IS_HTTPS" = 1 ] || say "Git logs in to GitHub now to read main and the tags. An SSH key may ask for Touch ID."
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
commit_tree=$(git rev-parse --verify -q "$commit^{tree}") && main_tree=$(git rev-parse --verify -q "$main^{tree}") ||
	cannot "Cannot check: git cannot read the files of HEAD $sc or origin/main $sm."
if [ "$commit_tree" != "$main_tree" ]; then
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
		"If that run failed and the code needs a change, or for a new release, run make bump VERSION=X.Y.Z, commit and merge to main."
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

# ---------------------------------------------------------------- test push
pushes="tested with git push --dry-run"
if [ "$mode" = check ] && [ -t 0 ]; then
	say '' "All quick checks passed for $tag at $sc. Now a test: may you push $tag to GitHub from here? Nothing is pushed." \
		"Git logs in to GitHub for it, and an SSH key may ask for Touch ID, once. After that make check runs alone to the end."
	ready
	until git_push_cmd push --dry-run --quiet origin "$commit:refs/tags/$tag"; do
		say '' "The test push failed (see above)." ${PUSH_HINT:+"$PUSH_HINT"} \
			"If you missed Touch ID, try it again here. For another cause, stop with Ctrl-C and fix that first."
		ready
	done
	say "You can push to origin. Nothing else needs you until make check ends."
elif [ "$mode" = check ]; then
	pushes="not tested, because there is no terminal here to ask for Touch ID"
	say "The test push is left out: there is no terminal here to ask for Touch ID."
fi

# ---------------------------------------------------------------- the checks of CI
# passed_before: make check passed on this commit in the last 24 hours (passed_min minutes ago).
passed_file=$(git rev-parse --git-path release-checked) || cannot "Cannot run: git rev-parse --git-path failed."
passed_before() {
	[ -f "$passed_file" ] && [ -r "$passed_file" ] || return 1
	read -r passed_commit passed_at passed_more <"$passed_file" || return 1
	[ "$passed_commit" = "$commit" ] && [ -z "$passed_more" ] || return 1
	printf '%s\n' "$passed_at" | grep -Eq '^[1-9][0-9]{9}$' || return 1
	passed_min=$((($(date +%s) - passed_at) / 60))
	[ "$(date +%s)" -ge "$passed_at" ] && [ "$passed_min" -lt 1440 ]
}
if [ "$mode" = publish ] && passed_before; then
	say "make check passed on $sc $passed_min minutes ago, so it does not run again here. GitHub runs it on the tag before it builds."
else
	rm -f "$passed_file"
	say "Running make check at $sc: every step of ci.yml (this takes some minutes)."
	if ! as_caller make --no-print-directory check; then
		refuse "Refused: make check fails at $sc (see above), so the release run would stop before it builds; nothing was published." \
			"Fix it, commit, merge to main, then run make release-check again." \
			"If the output above shows a problem on this machine instead (disk full, no network, a missing tool), fix that and run make release-check again."
	fi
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
	printf '%s %s\n' "$commit" "$(date +%s)" >"$passed_file" ||
		say "Could not write $passed_file, so the next make release runs make check again." >&2
fi

# ---------------------------------------------------------------- you, for the signature and the push
if [ "$mode" = publish ]; then
	while :; do
		say "Checking the packages once more: sh ci/kit.sh run rust-deny"
		as_caller sh ci/kit.sh run rust-deny
		case $? in
		0) ;;
		1)
			refuse "Refused: a check of the packages fails now (see above), so the release run would stop too; nothing was published." \
				"Fix it (make update, or make allow), commit, merge to main, then run make release-check again."
			;;
		*) cannot "Cannot check: the check of the packages could not run (see above); nothing was published. Fix that, then run make release again." ;;
		esac
		asked_at=$(date +%s)
		say '' "All checks passed for $tag at $sc. Two steps are left, and each may ask for Touch ID:" \
			"  1. Sign the tag $tag with your signing key. GitHub publishes only a signed tag." \
			"  2. Log in to GitHub and push the tag. GitHub then builds and publishes the release. This cannot be undone." \
			"Nothing is signed or pushed before you press a key."
		ready
		[ $(($(date +%s) - asked_at)) -ge 3600 ] || break
		say "More than an hour has passed since the packages were checked."
	done
fi

# ---------------------------------------------------------------- tag and release-tag.sh
if git rev-parse --verify -q "refs/tags/$tag" >/dev/null; then
	refuse "Refused: somebody made a local tag $tag while this ran; nothing was pushed. If it is not needed, delete it: git tag -d $tag"
fi
stage=tagged
if [ "$mode" = check ]; then
	git -c tag.gpgSign=false tag -a "$tag" -m "Release $tag" "$commit" ||
		cannot "Cannot run: git tag $tag failed (see above); nothing was published."
else
	say "1 of 2: signing $tag (git tag -s). Touch ID may ask now."
	until git tag -s "$tag" -m "Release $tag" "$commit"; do
		say '' "$tag was not signed (see above), and nothing was pushed." \
			"If you missed Touch ID, try it again here. For another cause, stop with Ctrl-C and fix that first; make check need not run again."
		ready
	done
fi
tag_object=$(git rev-parse --verify -q "refs/tags/$tag") || cannot "Cannot run: the tag $tag just made cannot be read."
sh "$HERE/ci/release-tag.sh" "$tag" "$commit"
case $? in
0) ;;
1) refuse "Refused: the tag $tag does not pass scripts/ci/release-tag.sh (see above)." ;;
*) cannot "Cannot check: scripts/ci/release-tag.sh could not check $tag (see above)." ;;
esac

# ---------------------------------------------------------------- check mode
if [ "$mode" = check ]; then
	git tag -d "$tag" >/dev/null 2>&1 || cannot "Cannot run: could not delete temporary local tag $tag; delete it with: git tag -d $tag"
	stage="done"
	say "Checked: version $version from Cargo.toml (newest tag on origin: ${newest:+v}${newest:-none}), $tag not on origin, clean working tree, Cargo.lock in sync, make check passes, push access $pushes." \
		"Ready to release $tag from $sc (on main, same files as origin/main $sm). In the next 24 hours make release skips make check for this commit: it signs the tag and pushes it, and CI builds and publishes Cloud Agent $tag."
	exit 0
fi

# ---------------------------------------------------------------- publish mode
while :; do
	remote_tag "$tag" ||
		cannot "Cannot check: git ls-remote origin failed right before pushing:" "$(indent "$rt_err")" ${FETCH_HINT:+"$FETCH_HINT"}
	if [ -n "$rt_obj" ]; then
		refuse "Refused: $tag appeared on origin while this ran; nothing was pushed. Run make release-check to see where it stands."
	fi
	say "2 of 2: pushing $tag to origin. Touch ID may ask now."
	stage=pushing
	if git_push_cmd push --no-follow-tags origin "refs/tags/$tag:refs/tags/$tag"; then
		stage=pushed
		break
	fi
	if ! remote_tag "$tag"; then
		cannot "Failed: git push failed, and git ls-remote cannot tell whether origin has $tag:" "$(indent "$rt_err")" ${FETCH_HINT:+"$FETCH_HINT"}
	fi
	if [ "$rt_obj" = "$tag_object" ]; then
		stage=pushed
		say "git push reported an error, but origin has the tag $tag; continuing."
		break
	fi
	stage=tagged
	if [ -n "$rt_obj" ]; then
		refuse "Failed: origin has a different $tag (tag object $rt_obj), not the one this run made; nothing was published." \
			"See who made it: git fetch origin refs/tags/$tag && git show FETCH_HEAD"
	fi
	say '' "$tag was not pushed (see above), so nothing was published. The signed tag is still here." ${PUSH_HINT:+"$PUSH_HINT"} \
		"If you missed Touch ID, try it again here. For another cause, stop with Ctrl-C (this deletes the local tag) and fix that first; make check need not run again."
	ready
done

say "Pushed $tag from $sc to origin; GitHub Actions will build the archives and publish Cloud Agent $tag: $release_url ($ACTIONS_URL)"
