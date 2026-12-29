#!/bin/sh
# Fetches the private git dependencies in PRIVATE_GIT (addresses) for the Cargo.toml files in MANIFESTS, with the read-only SSH deploy key in
# SDK_READ_KEY. Managed by the CI kit: never edit it here. Exit 0: everything is fetched, later steps run offline. 2: it is not.
set -eu

# GitHub's ED25519 host key, as published on docs.github.com, "GitHub's SSH key fingerprints", and on api.github.com/meta.
host='SHA256:+DiY3wvvV6TuJJhbpZisF/zLDA0zPMSvHdkr4UvCOqU'

die() {
    echo "fetch-private: $*" >&2
    exit 2
}
clean() {
    code=$?
    rm -rf "$dir"
    [ "$code" = 0 ] || exit 2
}

key=${SDK_READ_KEY:-}
unset SDK_READ_KEY
[ -n "$key" ] || die "SDK_READ_KEY is empty: store the deploy key as this secret; a workflow that calls ci.yml passes it on by name"
root=$(pwd -P)
[ -n "${PRIVATE_GIT:-}" ] && [ -n "${MANIFESTS:-}" ] || die "PRIVATE_GIT or MANIFESTS is empty: ci.yml takes them from its job plan"

dir=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/fetch-private.XXXXXX") || die "cannot make a temporary folder"
trap clean EXIT
trap 'exit 2' HUP INT TERM
dir=$(cd "$dir" && pwd -P)
case $dir in
    "$root"/*) die "the temporary folder is inside the checkout" ;;
    *[!A-Za-z0-9._/-]*) die "the path of the temporary folder has a special character" ;;
esac

# The scan is not trusted: only the one key with the published fingerprint may end up in known_hosts.
ssh-keyscan -T 30 -t ed25519 github.com > "$dir/known_hosts" 2> /dev/null || die "cannot reach github.com over SSH"
found=$(ssh-keygen -lf "$dir/known_hosts" | cut -d' ' -f2) || true
[ "$found" = "$host" ] || die "github.com did not show the host key that GitHub publishes"

for url in $PRIVATE_GIT; do
    case $url in
        *[!A-Za-z0-9._/:-]* | https://github.com/*/*/*) die "PRIVATE_GIT takes only https://github.com/OWNER/REPO" ;;
        https://github.com/?*/?*) url=${url%.git} ;;
        *) die "PRIVATE_GIT takes only https://github.com/OWNER/REPO" ;;
    esac
    printf '[url "ssh://git@%s"]\n\tinsteadOf = %s\n' "${url#https://}" "$url" >> "$dir/gitconfig"
done
mask=$(umask)
umask 077
printf '%s\n' "$key" | tr -d '\r' > "$dir/key"
umask "$mask"
unset key

export GIT_CONFIG_GLOBAL="$dir/gitconfig" GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0 CARGO_NET_GIT_FETCH_WITH_CLI=true
export GIT_SSH_COMMAND="ssh -F /dev/null -i $dir/key -o IdentitiesOnly=yes -o IdentityAgent=none -o BatchMode=yes \
-o StrictHostKeyChecking=yes -o UserKnownHostsFile=$dir/known_hosts -o GlobalKnownHostsFile=/dev/null \
-o HostKeyAlgorithms=ssh-ed25519 -o ConnectTimeout=30"
for manifest in $MANIFESTS; do
    cargo fetch --locked --manifest-path "$manifest" || die "cargo could not fetch the dependencies of $manifest"
done
echo "fetch-private: ok"
