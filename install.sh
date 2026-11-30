#!/bin/sh
# Installs the cloud-agent release binary for this machine into a folder you own; needs no sudo and no Rust.
# Usage: curl -fsSL https://github.com/SilvanaOne/silvana-book-agent/releases/latest/download/install.sh | sh
set -eu

REPO="SilvanaOne/silvana-book-agent"
dir_given=${INSTALL_DIR:+yes}
INSTALL_DIR="${INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${VERSION:-}"

say() { printf 'cloud-agent install: %s\n' "$*"; }
fail() {
    printf 'cloud-agent install: %s\n' "$*" >&2
    exit 1
}

machine="$(uname -s) $(uname -m)"
if [ "$machine" = "Darwin x86_64" ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = 1 ]; then
    machine="Darwin arm64"
fi
case $machine in
    "Darwin arm64") platform=macos-silicon ;;
    "Linux x86_64" | "Linux amd64") platform=x86_64-linux ;;
    "Linux aarch64" | "Linux arm64") platform=arm64-linux ;;
    "Darwin x86_64") fail "there is no build for Intel Macs; build from source: cargo build --release -p cli" ;;
    *) fail "there is no build for $(uname -s) $(uname -m)" ;;
esac
archive="cloud-agent-$platform.tar.gz"

case $VERSION in
    "" | v*) ;;
    *) VERSION="v$VERSION" ;;
esac
if [ -n "${CLOUD_AGENT_RELEASE_URL:-}" ]; then
    base=$CLOUD_AGENT_RELEASE_URL
elif [ -n "$VERSION" ]; then
    base="https://github.com/$REPO/releases/download/$VERSION"
else
    base="https://github.com/$REPO/releases/latest/download"
fi

if command -v curl >/dev/null 2>&1; then
    fetch() { curl -fsSL --retry 3 -o "$2" "$1"; }
elif command -v wget >/dev/null 2>&1; then
    fetch() { wget -q -O "$2" "$1"; }
else
    fail "needs curl or wget"
fi
if command -v sha256sum >/dev/null 2>&1; then
    sha256() { sha256sum "$1" | cut -d ' ' -f 1; }
elif command -v shasum >/dev/null 2>&1; then
    sha256() { shasum -a 256 "$1" | cut -d ' ' -f 1; }
else
    fail "needs sha256sum or shasum"
fi

shadow=""
if [ -z "$dir_given" ]; then
    found=$(command -v cloud-agent 2>/dev/null || true)
    case $found in
        /*)
            if [ -w "$(dirname "$found")" ]; then
                INSTALL_DIR=$(dirname "$found")
            else
                shadow=$found
            fi
            ;;
    esac
fi

mkdir -p "$INSTALL_DIR" 2>/dev/null || fail "cannot create $INSTALL_DIR; set INSTALL_DIR to a folder you own"
[ -w "$INSTALL_DIR" ] || fail "cannot write to $INSTALL_DIR; set INSTALL_DIR to a folder you own (this installer never uses sudo)"

dest="$INSTALL_DIR/cloud-agent"
new="$INSTALL_DIR/.cloud-agent.new.$$"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"; rm -f "$new"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

say "downloading $archive (${VERSION:-latest release})"
fetch "$base/$archive" "$tmp/$archive" || fail "download failed: $base/$archive"
fetch "$base/checksums.txt" "$tmp/checksums.txt" || fail "download failed: $base/checksums.txt"
want=$(awk -v f="$archive" '$2 == f || $2 == "*" f { print $1; exit }' "$tmp/checksums.txt")
[ -n "$want" ] || fail "checksums.txt has no line for $archive; nothing installed"
got=$(sha256 "$tmp/$archive")
[ "$got" = "$want" ] || fail "checksum mismatch for $archive (expected $want, got $got); nothing installed"

tar -xzf "$tmp/$archive" -C "$tmp" 2>"$tmp/tar.err" || {
    cat "$tmp/tar.err" >&2
    fail "cannot unpack $archive"
}
[ -f "$tmp/cloud-agent" ] && [ ! -L "$tmp/cloud-agent" ] || fail "$archive holds no cloud-agent file"

if [ -e "$dest" ]; then
    was=$("$dest" --version 2>/dev/null) || was="an older build"
    say "upgrading $dest ($was); a running agent keeps its file until it restarts"
fi
cp "$tmp/cloud-agent" "$new" || fail "cannot write $new"
chmod 755 "$new"
if [ "$(uname -s)" = Darwin ]; then
    xattr -d com.apple.quarantine "$new" 2>/dev/null || true
fi
mv -f "$new" "$dest" || fail "cannot replace $dest"

v=$("$dest" --version 2>/dev/null) || v=""
say "installed ${v:-cloud-agent ${VERSION:-latest release} (this build has no --version)} at $dest"

case ":$PATH:" in
    *":$INSTALL_DIR:"* | *":$INSTALL_DIR/:"*)
        found=$(command -v cloud-agent 2>/dev/null || true)
        if [ -n "$found" ] && [ ! "$found" -ef "$dest" ]; then
            say "note: $found comes first on PATH, not $dest"
        fi
        ;;
    *)
        if [ "$INSTALL_DIR" = "$HOME/.local/bin" ]; then entry='$HOME/.local/bin'; else entry=$INSTALL_DIR; fi
        line="export PATH=\"$entry:\$PATH\""
        case "$(basename "${SHELL:-sh}")" in
            zsh) rc="$HOME/.zshrc" ;;
            bash) if [ "$(uname -s)" = Darwin ]; then rc="$HOME/.bash_profile"; else rc="$HOME/.bashrc"; fi ;;
            *) rc="$HOME/.profile" ;;
        esac
        if [ "${NO_MODIFY_PATH:-0}" = 1 ]; then
            say "$INSTALL_DIR is not on PATH; add this line to $rc: $line"
        elif grep -qsF "$line" "$rc"; then
            say "$rc already adds $INSTALL_DIR to PATH: open a new terminal, or run in this one: $line"
        elif printf '\n# cloud-agent\n%s\n' "$line" 2>/dev/null >>"$rc"; then
            say "added $INSTALL_DIR to PATH in $rc: open a new terminal, or run in this one: $line"
        else
            say "$INSTALL_DIR is not on PATH and $rc cannot be written; add this line yourself: $line"
        fi
        ;;
esac
if [ -n "$shadow" ]; then
    say "note: the older $shadow stays (its folder needs sudo); remove it with: sudo rm $shadow"
fi
if [ -f ./cloud-agent ] && [ ! ./cloud-agent -ef "$dest" ]; then
    say "note: this folder has its own older ./cloud-agent; type cloud-agent instead, or delete it"
fi
say "next: cloud-agent --help"
