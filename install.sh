#!/bin/sh
# Install fit from its GitHub releases:
#
#   curl -fsSL https://github.com/akacolf/fit/releases/latest/download/install.sh | sh
#
# FIT_VERSION       version to install, such as 0.3.0 (default: the latest release)
# FIT_INSTALL_DIR   where to put the binary (default: ~/.local/bin)

set -eu

repo="https://github.com/akacolf/fit"

fail() {
    echo "fit install: $*" >&2
    exit 1
}

download() {
    curl --proto '=https' --tlsv1.2 -fsSL --retry 3 --connect-timeout 20 "$@"
}

find_target() {
    os=$(uname -s)
    arch=$(uname -m)
    case "$os" in
        Darwin)
            # A shell running under Rosetta reports x86_64 on Apple silicon.
            if [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = 1 ]; then
                arch=arm64
            fi
            suffix=apple-darwin
            ;;
        Linux) suffix=unknown-linux-gnu ;;
        *) fail "there is no binary for $os" ;;
    esac
    case "$arch" in
        x86_64 | amd64) arch=x86_64 ;;
        arm64 | aarch64) arch=aarch64 ;;
        *) fail "there is no binary for $os on $arch; build it with: cargo install --git $repo" ;;
    esac
    target="$arch-$suffix"
}

find_tag() {
    if [ -n "${FIT_VERSION:-}" ]; then
        tag="v${FIT_VERSION#v}"
        return
    fi
    url=$(download -I -o /dev/null -w '%{url_effective}' "$repo/releases/latest") ||
        fail "could not look up the latest release"
    tag=${url##*/}
    case "$tag" in
        v[0-9]*) ;;
        *) fail "could not find the latest release at $url" ;;
    esac
}

check_sum() {
    expected=$(cut -d ' ' -f 1 "$1.sha256")
    if command -v sha256sum >/dev/null 2>&1; then
        actual=$(sha256sum "$1")
    elif command -v shasum >/dev/null 2>&1; then
        actual=$(shasum -a 256 "$1")
    else
        fail "need sha256sum or shasum to check the download"
    fi
    [ -n "$expected" ] && [ "${actual%% *}" = "$expected" ] ||
        fail "the checksum of the download does not match; nothing was installed"
}

check_git() {
    version=$(git --version 2>/dev/null | cut -d ' ' -f 3) || true
    major=${version%%.*}
    rest=${version#*.}
    minor=${rest%%.*}
    case "$major:$minor" in
        *[!0-9:]* | :* | *:) echo "fit needs git 2.38 or newer, and git was not found." ;;
        *)
            if [ "$major" -lt 2 ] || { [ "$major" -eq 2 ] && [ "$minor" -lt 38 ]; }; then
                echo "fit needs git 2.38 or newer, and you have $version."
            fi
            ;;
    esac
}

check_path() {
    found=$(command -v fit || true)
    if [ -z "$found" ]; then
        echo "$dir is not on your PATH. Add this to your shell profile:"
        echo "  export PATH=\"$dir:\$PATH\""
    elif [ "$found" != "$dir/fit" ]; then
        echo "Another fit comes first on your PATH: $found"
    fi
}

# Everything runs from here, so a script cut off mid-download does nothing.
main() {
    command -v curl >/dev/null 2>&1 || fail "need curl"
    command -v tar >/dev/null 2>&1 || fail "need tar"
    dir=${FIT_INSTALL_DIR:-${HOME:?}/.local/bin}
    find_target
    find_tag

    name="fit-$tag-$target"
    tmp=$(mktemp -d)
    staged=
    trap 'rm -rf "$tmp"; [ -z "$staged" ] || rm -f "$staged"' EXIT
    trap 'exit 1' HUP INT TERM

    echo "Downloading fit $tag for $target"
    for file in "$name.tar.gz" "$name.tar.gz.sha256"; do
        download -o "$tmp/$file" "$repo/releases/download/$tag/$file" ||
            fail "could not download $file"
    done
    check_sum "$tmp/$name.tar.gz"
    tar -xzf "$tmp/$name.tar.gz" -C "$tmp"

    # Stage next to the destination, so the final move is atomic, and make sure
    # the binary runs here before replacing one that works.
    mkdir -p "$dir" || fail "could not create $dir"
    dir=$(CDPATH='' cd "$dir" && pwd)
    [ ! -d "$dir/fit" ] || fail "$dir/fit is a directory"
    staged=$(mktemp "$dir/.fit.XXXXXX") || fail "could not write to $dir"
    cp "$tmp/$name/fit" "$staged"
    chmod 755 "$staged"
    "$staged" --version >/dev/null ||
        fail "the binary does not run on this system; build it with: cargo install --git $repo"
    mv -f "$staged" "$dir/fit"
    staged=

    echo "Installed $("$dir/fit" --version) to $dir/fit"
    check_git
    check_path
}

main
