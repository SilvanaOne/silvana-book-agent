#!/bin/sh
# Checks what compiles this repository: exactly one stable Rust, and no compiler settings from outside the repository.
#
#   sh ci/check-build-env.sh RELEASE                (such as 1.100.1; from the repository's root)
#
#   - rustc -vV and cargo -vV report exactly RELEASE from a stable toolchain, and RUSTUP_TOOLCHAIN names no folder.
#   - No variable changes compiler flags, the compiler, clippy or its settings, the lockfile or how tests start.
#   - The same for cargo's settings in the home folder and in the folders above the repository. Files of the repository
#     itself are checked by the kit, which reads what git knows. So git may ignore none of them.
#
# Exit 0: as expected. 1: findings, one line `finding: ...` each. 2: the check could not run.

set -u

say() { printf 'check-build-env: %s\n' "$*"; }
status=0
finding() {
    printf 'finding: %s\n' "$*"
    status=1
}

case ${1:-} in
    [0-9]*.[0-9]*.[0-9]*) want=$1 ;;
    *) want='' ;;
esac
if [ $# -ne 1 ] || [ -z "$want" ]; then
    say "usage: check-build-env.sh RELEASE, such as 1.100.1"
    exit 2
fi

names=$(awk 'BEGIN { for (n in ENVIRON) if (ENVIRON[n] != "") print n }' | sort) || exit 2
for v in $names; do
    case $v in
        RUSTFLAGS | RUSTDOCFLAGS | CARGO_ENCODED_RUSTFLAGS | CARGO_ENCODED_RUSTDOCFLAGS | CARGO_BUILD_RUSTFLAGS | \
            CARGO_BUILD_RUSTDOCFLAGS | CARGO_HOST_RUSTFLAGS | CARGO_TARGET_*_RUSTFLAGS | CARGO_TARGET_*_RUSTDOCFLAGS | \
            RUSTC | RUSTDOC | CARGO_BUILD_RUSTC | CARGO_BUILD_RUSTDOC | RUSTC_WRAPPER | RUSTC_WORKSPACE_WRAPPER | \
            CARGO_BUILD_RUSTC_WRAPPER | CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER | CARGO_TARGET_*_RUNNER | CARGO_HOST_RUNNER | \
            RUSTC_BOOTSTRAP | CARGO_UNSTABLE_* | CARGO_RESOLVER_LOCKFILE_PATH | CARGO_BUILD_TARGET | CARGO_ALIAS_* | \
            CLIPPY_CONF_DIR | CLIPPY_ARGS)
            finding "environment: $v is set: it changes how the code is compiled or checked, so nothing may set it" ;;
    esac
done
case ${RUSTUP_TOOLCHAIN:-} in
    */*) finding "environment: RUSTUP_TOOLCHAIN names a folder, not a release" ;;
esac

# check_config LABEL FILE: a cargo settings file outside the repository. It looks for `name =`, also in inline tables.
settings='rustflags|rustdocflags|rustc|rustdoc|rustc-wrapper|rustc-workspace-wrapper|runner|clippy|lockfile-path|target|include'
settings="$settings|paths|overflow-checks|debug-assertions|RUSTC_BOOTSTRAP|CLIPPY_CONF_DIR|CLIPPY_ARGS"
check_config() {
    [ -e "$2" ] || return 0
    [ -r "$2" ] || { say "cannot read $2"; exit 2; }
    keys=$(grep -v '^[[:space:]]*#' "$2" | grep -oE "(^|[^A-Za-z0-9_-])($settings)[\"']?[[:space:]]*=" | grep -oE '[A-Za-z_-]{5,}' | sort -u)
    for key in $keys; do
        finding "cargo settings $1: $key is set: compiler settings belong into the repository"
    done
}
cargo_home=${CARGO_HOME:-${HOME:-}/.cargo}
for name in config config.toml; do check_config "in the home folder ($name)" "$cargo_home/$name"; done
folder=$(pwd -P) || exit 2
while [ "$folder" != / ] && [ -n "$folder" ]; do
    folder=${folder%/*}
    [ "$folder/.cargo" = "$cargo_home" ] && continue
    for name in config config.toml; do check_config "above the repository ($name)" "$folder/.cargo/$name"; done
done

listed=$(git -c core.quotePath=false status --porcelain --ignored=matching --untracked-files=all 2>&1) || {
    say "cannot list what git ignores: $listed"
    exit 2
}
while IFS= read -r path && [ -n "$path" ]; do
    for file in "$path" "${path%/}/config" "${path%/}/config.toml"; do
        [ -f "$file" ] || continue
        finding "cargo settings: $file: git ignores this file, so GitHub does not have it: delete it, or take it out of .gitignore"
    done
done << LIST
$(printf '%s\n' "$listed" | sed -n 's/"$//; s/^!! "\{0,1\}//p' | grep -E '(^|/)\.cargo(/(config(\.toml)?)?)?$')
LIST
[ ! -L .cargo ] || finding "cargo settings: .cargo is a link, so the kit does not see the file behind it: make it a folder"

# check_tool TOOL: TOOL -vV reports release $want from a stable toolchain.
check_tool() {
    out=$("$1" -vV 2>&1) || { say "cannot run '$1 -vV': $out"; exit 2; }
    first=$(printf '%s\n' "$out" | sed -n 1p)
    release=$(printf '%s\n' "$out" | sed -n 's/^release: //p')
    say "$first"
    case "$first $release" in
        *nightly* | *beta* | *-dev*) finding "$1: $first is not a stable release" ;;
    esac
    [ "$release" = "$want" ] || finding "$1: release '$release' runs here, expected is $want"
}
check_tool rustc
check_tool cargo

[ "$status" -eq 0 ] && say "ok: rustc and cargo $want, stable; no compiler settings from outside the repository"
exit "$status"
