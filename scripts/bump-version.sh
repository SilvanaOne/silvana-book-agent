#!/bin/sh
# make bump [VERSION=X.Y.Z]: sets [workspace.package] version in Cargo.toml, and in Cargo.lock the version of
# each crate that inherits it. Without VERSION=, proposes the next patch version X.Y.(Z+1) after confirmation.
# The lockfiles below tools/ get it too. Exit: 0 done, 1 refused, 2 cannot run; unless done, all files stay as they were.
set -u

refuse() {
	printf 'Refused: %s\n' "$*" >&2
	exit 1
}
cannot() {
	printf 'Cannot %s\n' "$*" >&2
	exit 2
}
is_version() { printf '%s\n' "$1" | grep -Eq '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'; }
newest_of() { sort -t. -k1,1n -k2,2n -k3,3n | tail -n 1; }
next_after() { printf '%s\n' "$1" | awk -F. '{ print $1 "." $2 "." $3 + 1 }'; }

cd "$(dirname -- "$0")/.." || cannot "run: cannot enter the repository"
new=${1:-}
from=${2:-}
old=$(awk '/^\[/ { on = ($0 == "[workspace.package]") } on && /^version = "/ { gsub(/^version = "|"$/, ""); print }' Cargo.toml)
is_version "$old" || cannot "read [workspace.package] version = \"X.Y.Z\" in Cargo.toml"

if [ "$from" = "command line" ]; then
	[ -n "$new" ] ||
		refuse "VERSION= is empty; give the new version as X.Y.Z, for example: make bump VERSION=$(next_after "$old"), or run make bump without VERSION=."
	prompt=0
elif [ -n "$new" ]; then
	prompt=0
else
	prompt=1
fi

if [ "$prompt" = 0 ]; then
	case $new in
		v*) is_version "${new#v}" && refuse "give the version without the v: make bump VERSION=${new#v}" ;;
	esac
	is_version "$new" ||
		refuse "give the new version as X.Y.Z, for example: make bump VERSION=$(next_after "$old") (Cargo.toml says $old)."
fi

released=
if tags=$(GIT_TERMINAL_PROMPT=0 git ls-remote --tags --refs origin 'refs/tags/v*' 2>/dev/null); then
	released=$(printf '%s\n' "$tags" | sed -n 's|^.*refs/tags/v\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)$|\1|p' | newest_of)
else
	echo "Not compared with the released versions: git cannot reach origin. make release-check does it later." >&2
fi

if [ "$prompt" = 1 ]; then
	base=$old
	if [ -n "$released" ] && [ "$(printf '%s\n' "$base" "$released" | newest_of)" = "$released" ]; then
		base=$released
	fi
	new=$(next_after "$base")
	[ -t 0 ] ||
		refuse "no VERSION given and standard input is not a terminal; run interactively or pass make bump VERSION=$new (Cargo.toml says $old)."
	if [ -n "$released" ] && [ "$released" != "$old" ]; then
		printf 'Bump version %s -> %s (newest tag on origin: v%s)? [y/N]: ' "$old" "$new" "$released"
	else
		printf 'Bump version %s -> %s? [y/N]: ' "$old" "$new"
	fi
	answer=
	IFS= read -r answer || {
		printf '\n'
		answer=
	}
	case $answer in
		y | Y | [yY][eE][sS]) ;;
		*) refuse "cancelled; Cargo.toml stays at $old." ;;
	esac
fi

if [ -n "$released" ] && [ "$(printf '%s\n' "$released" "$new" | newest_of)" = "$released" ]; then
	refuse "$new is not above v$released, the newest tag on origin; for example: make bump VERSION=$(next_after "$released")."
fi

work=$(mktemp -d) || cannot "create a temporary directory"
finished=
# The tools have a workspace and a lockfile of their own, which also hold the version of our crates.
tools='tools/hash-oracle tools/hash-oracle/fuzz tools/tx-replay'
files="Cargo.toml Cargo.lock"
for tool in $tools; do files="$files $tool/Cargo.lock"; done
copy() {
	for file in $files; do
		mkdir -p "$2/$(dirname "$file")" && cp -p "$1/$file" "$2/$file" || return 1
	done
}
cleanup() {
	if [ -z "$finished" ] && ! copy "$work" .; then
		echo "Cannot put Cargo.toml and the lockfiles back; the copies are in $work" >&2
		return
	fi
	rm -rf "$work"
}
copy . "$work" || cannot "back up Cargo.toml and the lockfiles"
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

awk -v new="$new" '/^\[/ { on = ($0 == "[workspace.package]") } on && /^version = "/ { $0 = "version = \"" new "\"" } { print }' \
	"$work/Cargo.toml" >Cargo.toml || cannot "write Cargo.toml"
cargo update --workspace --offline --quiet ||
	cannot "update Cargo.lock (see above); Cargo.toml and Cargo.lock are as they were."
if diff "$work/Cargo.lock" Cargo.lock | grep '^[<>]' | grep -Evq '^[<>] version = "'; then
	refuse "Cargo.lock needs more than the new version: it does not match Cargo.toml's dependencies. Run make update first. Nothing changed."
fi
cargo metadata --locked --offline --format-version 1 >/dev/null ||
	cannot "use the new Cargo.lock (see above); Cargo.toml and Cargo.lock are as they were."

for tool in $tools; do
	cargo update --workspace --offline --quiet --manifest-path "$tool/Cargo.toml" &&
		cargo metadata --locked --offline --format-version 1 --manifest-path "$tool/Cargo.toml" >/dev/null ||
		cannot "update $tool/Cargo.lock (see above); Cargo.toml and the lockfiles are as they were."
	if diff "$work/$tool/Cargo.lock" "$tool/Cargo.lock" | grep '^[<>]' | grep -Evq '^[<>] version = "'; then
		refuse "$tool/Cargo.lock needs more than the new version. Run cargo update --workspace --manifest-path $tool/Cargo.toml, then make check. Nothing changed."
	fi
done

crates=$(diff "$work/Cargo.lock" Cargo.lock | grep -c '^> version = "')
finished=1
if [ "$old" = "$new" ] && [ "$crates" = 0 ]; then
	echo "Cargo.toml and Cargo.lock already say $new."
else
	echo "Version $new is set in Cargo.toml and for $crates crates in Cargo.lock. Commit these files and the lockfiles below tools/."
fi
