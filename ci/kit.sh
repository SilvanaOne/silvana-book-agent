#!/bin/sh
# Starts the private CI kit that ci/kit.lock names, from the top folder of the repository: sh ci/kit.sh COMMAND, such as `check`.
# The kit never stands in this repository. Managed by the kit: never edit it here. Exit 0 and 1: the kit's answer. 2: it could not run.
set -eu
mask=$(umask)
umask 077
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_NAMESPACE GIT_PREFIX
home=SilvanaOne/ci-kit
# GitHub's ED25519 host key, as published on docs.github.com, "GitHub's SSH key fingerprints".
host='SHA256:+DiY3wvvV6TuJJhbpZisF/zLDA0zPMSvHdkr4UvCOqU'
case ${GITHUB_ACTIONS:-} in true) github=1 ;; *) github='' ;; esac

die() {
    echo "kit: $*" >&2
    exit 2
}
field() { sed -n "s/^$1 = \"\([0-9a-z.-]*\)\"\$/\1/p" ci/kit.lock; }

# One number for the folders kit and files of $1. A link counts as a link, so it never stands for the file behind it.
digest() {
    (cd "$1" && python3 -I -B -c '
import hashlib, os
rows = []
for top in ("kit", "files"):
    for folder, folders, names in os.walk(top):
        for path in (os.path.join(folder, n) for n in folders + names):
            if os.path.islink(path):
                rows.append(f"link {os.readlink(path)}  {path}\n")
            elif os.path.isfile(path):
                data = open(path, "rb").read()
                rows.append(f"{hashlib.sha256(data).hexdigest()}  {path}\n")
print(hashlib.sha256("".join(sorted(rows)).encode()).hexdigest())')
}

# take CLONE COMMIT PATH...: these paths of this commit, in $tmp/new.
take() {
    from=$1
    shift
    git -C "$from" archive -o "$tmp/kit.tar" "$@" && mkdir "$tmp/new" && tar -xf "$tmp/kit.tar" -C "$tmp/new" || die "cannot unpack the kit"
}

# The clone on this machine. Only its commits count, so its working files may be at any state.
find_clone() {
    clone=${KIT_SOURCE:-$HOME/Documents/Silvana/ci-kit}
    git -C "$clone" cat-file -e HEAD:sync.py 2> /dev/null || die "no clone of the private CI kit at $clone. GitHub runs the same checks, so only \
a maintainer needs it: clone https://github.com/$home, or set KIT_SOURCE to the folder of your clone"
    clone=$(realpath "$clone")
}
newest() { git -C "$clone" tag --list 'v[0-9]*.[0-9]*.[0-9]*' --sort=-v:refname | head -n 1; }

# signed TAG: puts its commit into `at`. The tag needs the signature of a key that the owner's git trusts, by a file outside of the clone.
signed() {
    [ -n "$1" ] || die "$clone has no release yet: git -C $clone fetch --tags"
    signers=$(git -C "$clone" config --type=path --get gpg.ssh.allowedSignersFile) || signers=
    # Like git: a relative name counts from the top of the clone.
    case $(cd "$clone" && realpath "${signers:-/}" 2> /dev/null || echo "$signers") in
        "$clone"/*) die "gpg.ssh.allowedSignersFile names a file in the clone $clone: it must be outside" ;;
    esac
    git -C "$clone" -c gpg.minTrustLevel=fully verify-tag "refs/tags/$1" 2> "$tmp/log" ||
        die "$clone: the tag $1 is missing, or not signed by the owner of the kit. After git -C $clone fetch --tags, git says: $(tail -n 1 "$tmp/log")"
    [ "$(git -C "$clone" for-each-ref --format='%(tag)' "refs/tags/$1")" = "$1" ] || die "$clone: the tag $1 was signed under another name"
    at=$(git -C "$clone" rev-parse --verify --quiet "refs/tags/$1^{commit}")
}

read_lock() {
    [ -f ci/kit.lock ] || die "no ci/kit.lock here: start it from the top folder of a repository that uses the kit"
    version=$(field version) commit=$(field commit) want=$(field digest)
    case $version in
        *-dev) [ -z "$github" ] || die "ci/kit.lock names a trial of the kit: sh ci/kit.sh sync --take-over takes the newest release" ;;
        *) [ -n "$version" ] && [ "${#commit}" = 64 ] && [ "${#want}" = 64 ] || die "ci/kit.lock is damaged: make kit-sync writes it again" ;;
    esac
}

# GitHub: the release of ci/kit.lock, with the read-only key. A log may be public, so nothing that git or ssh says reaches it.
load() {
    [ -n "${CI_KIT_READ_KEY:-}" ] || die "this run has no key for the CI kit. A pull request from a fork never gets it: a maintainer reads the \
change and pushes it to a branch of this repository. Else store the secret CI_KIT_READ_KEY; a workflow that calls ci.yml passes it on by name"
    printf '%s\n' "$CI_KIT_READ_KEY" | tr -d '\r' > "$tmp/key"
    unset CI_KIT_READ_KEY
    export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0
    export GIT_SSH_COMMAND="ssh -F /dev/null -i '$tmp/key' -o IdentitiesOnly=yes -o IdentityAgent=none -o BatchMode=yes -o ConnectTimeout=20 \
-o StrictHostKeyChecking=yes -o UserKnownHostsFile='$tmp/hosts' -o GlobalKnownHostsFile=/dev/null -o HostKeyAlgorithms=ssh-ed25519"
    git init -q --bare --object-format=sha256 "$tmp/git"
    tag=refs/tags/v$version
    for wait in 5 20 ''; do
        if ssh-keyscan -T 20 -t ed25519 github.com > "$tmp/hosts" 2> /dev/null && [ -s "$tmp/hosts" ]; then
            [ "$(ssh-keygen -lf "$tmp/hosts" | cut -d' ' -f2)" = "$host" ] || die "github.com did not show the host key that GitHub publishes"
            timeout 60 git -C "$tmp/git" fetch -q --depth 1 --no-tags "git@github.com:$home.git" "+$tag:$tag" "$@" > "$tmp/log" 2>&1 && break
            if grep -qE 'Permission denied|Repository not found' "$tmp/log"; then
                die "GitHub refuses CI_KIT_READ_KEY: its public half must be a deploy key of $home, and deploy keys must be allowed there"
            elif grep -q 'find remote ref' "$tmp/log"; then
                die "$home has no release $version"
            fi
        fi
        [ -n "$wait" ] || die "GitHub did not give the kit in three tries: start this run again"
        sleep "$wait"
    done
    rm -f "$tmp/key"
    [ "$(git -C "$tmp/git" rev-parse "$tag^{commit}")" = "$commit" ] || die "release $version is not the commit of ci/kit.lock"
    take "$tmp/git" "$commit" kit files
    [ "$(digest "$tmp/new")" = "$want" ] || die "the files of release $version are not those of ci/kit.lock"
    [ $# = 0 ] || git -C "$tmp/git" show refs/heads/main:RELEASES.toml > "$RUNNER_TEMP/ci-kit-RELEASES.toml"
    place=$RUNNER_TEMP/ci-kit
    rm -rf "$place"
    mv "$tmp/new" "$place"
    echo "kit $version: loaded"
}

# Puts the folder with the kit into `place`: the loaded one on GitHub, else the one in the cache, which comes out of the clone.
find_kit() {
    if [ -n "$own" ]; then
        place=$PWD KIT_RELEASES=$PWD/RELEASES.toml
        return
    fi
    read_lock
    if [ -n "$github" ]; then
        place=$RUNNER_TEMP/ci-kit
        [ -d "$place" ] || die "this job did not load the kit: it needs the step \`sh ci/kit.sh load\`"
        [ "$(digest "$place")" = "$want" ] || die "the loaded kit is not the one of ci/kit.lock"
        [ ! -f "$place-RELEASES.toml" ] || KIT_RELEASES=$place-RELEASES.toml
        return
    fi
    if [ "${version%-dev}" != "$version" ]; then
        find_clone
        place=$clone
        echo "kit: a trial: the files of $clone as they are now. GitHub refuses it" >&2
        return
    fi
    place=${XDG_CACHE_HOME:-$HOME/.cache}/ci-kit/kit-$commit
    if [ ! -d "$place" ] || [ "$(digest "$place")" != "$want" ]; then
        find_clone
        signed "v$version"
        [ "$at" = "$commit" ] || die "ci/kit.lock names another commit than the signed release $version. A release never changes: see docs/incident.md of the kit, The kit was changed"
        take "$clone" "$commit" kit files
        [ "$(digest "$tmp/new")" = "$want" ] || die "the files of release $version are not those of ci/kit.lock. A release never changes: see docs/incident.md of the kit, The kit was changed"
        mkdir -p "${place%/*}"
        # Another run may have put it there in the meantime, and may be running from it: then `mv` ends inside of its folder, or refuses.
        [ ! -d "$place" ] || [ "$(digest "$place")" = "$want" ] || rm -rf "$place"
        mv "$tmp/new" "$place" 2> /dev/null || :
        rm -rf "$place/new"
        [ "$(digest "$place")" = "$want" ] || die "cannot write the kit to $place: start it again"
    fi
    # Only data: since when is there a newer release?
    if (find_clone) 2> /dev/null; then
        find_clone
        ! git -C "$clone" show "refs/tags/$(newest):RELEASES.toml" > "$tmp/RELEASES.toml" 2> /dev/null || KIT_RELEASES=$tmp/RELEASES.toml
    fi
}

tmp=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/ci-kit.XXXXXX") || exit 2
# Every end that is not the kit's own answer is a 2, also when the shell itself stops at a command.
ended=
trap 'rm -rf "$tmp"; [ -n "$ended" ] || exit 2' EXIT
trap 'exit 2' HUP INT TERM
# The kit's own repository uses its own files.
own=
if [ -n "$github" ]; then
    [ "${GITHUB_REPOSITORY:-}" != "$home" ] || own=1
elif [ -f sync.py ] && [ "$(pwd -P)" = "$(cd "${KIT_SOURCE:-$HOME/Documents/Silvana/ci-kit}" 2> /dev/null && pwd -P)" ]; then
    own=1
fi
export KIT_RELEASES=
command=${1:-}
case $command in
    load)
        [ -n "$github" ] || die "load is for GitHub: here every command finds the kit by itself"
        if [ -z "$own" ]; then
            read_lock
            case ${2:-} in
                '') load ;;
                releases) load +refs/heads/main:refs/heads/main ;;
                *) die "load $2: unknown" ;;
            esac
        fi
        ended=1
        exit 0
        ;;
    init | sync)
        [ -z "$github" ] || die "$command is not for GitHub"
        shift
        if [ -n "$own" ]; then
            set -- sync.py "$command" "$PWD" "$@"
        else
            find_clone
            signed "$(newest)"
            take "$clone" "$at" kit files seeds sync.py RELEASES.toml
            set -- "$tmp/new/sync.py" "$command" "$PWD" "--commit=$at" "$@"
        fi
        ;;
    *)
        [ -z "${CI_KIT_READ_KEY:-}" ] || die "only the step \`load\` may have CI_KIT_READ_KEY"
        find_kit
        set -- "$place/kit/kit.py" "$@"
        ;;
esac
umask "$mask"
code=0
python3 -I -B "$@" || code=$?
[ "$code" -le 2 ] || code=2
ended=1
exit "$code"
