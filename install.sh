#!/bin/sh
# Install fit from its GitHub releases:
#
#   curl -fsSL https://github.com/akacolf/fit/releases/latest/download/install.sh | sh
#
# FIT_VERSION       version to install, such as 0.3.0 (default: the latest release)
# FIT_INSTALL_DIR   where to put the binary (default: ~/.local/bin)
# FIT_AGENTS        no: do not teach the coding agents on this computer to use fit
#                   refresh: only bring up to date what they were taught before

set -eu

repo="https://github.com/akacolf/fit"

fail() {
    echo "fit install: $*" >&2
    exit 1
}

download() {
    curl --proto '=https' --tlsv1.2 -fsSL --retry 3 --connect-timeout 20 "$@"
}

# The usual binary needs glibc 2.35. The one for musl needs nothing of the system.
find_libc() {
    version=$(getconf GNU_LIBC_VERSION 2>/dev/null || true)
    case "$version" in
        "glibc 2."*)
            minor=${version#glibc 2.}
            if [ "${minor%%.*}" -ge 35 ]; then echo gnu; else echo musl; fi
            ;;
        *) echo musl ;;
    esac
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
        Linux) suffix=unknown-linux-$(find_libc) ;;
        *) fail "there is no binary for $os" ;;
    esac
    case "$arch" in
        x86_64 | amd64) arch=x86_64 ;;
        arm64 | aarch64) arch=aarch64 ;;
        *) fail "there is no binary for $os on $arch; build it with: cargo install --locked fit-vcs" ;;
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

check_path() {
    found=$(command -v fit || true)
    if [ -z "$found" ]; then
        echo "$dir is not on your PATH. Add this to your shell profile:"
        echo "  export PATH=\"$dir:\$PATH\""
    elif [ "$found" != "$dir/fit" ]; then
        echo "Another fit comes first on your PATH: $found"
    fi
}

# Give the coding agents on this computer a skill about fit. It is no reason to fail if this
# does not work: fit itself is installed.
teach_agents() {
    case "${FIT_AGENTS:-add}" in
        no) return ;;
        refresh) how=refresh ;;
        *) how=add ;;
    esac
    # Versions before 0.13.0 cannot do this.
    "$dir/fit" agents --help >/dev/null 2>&1 || return 0
    "$dir/fit" agents "$how" || echo "To try this again: fit agents $how"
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
        fail "the binary does not run on this system; build it with: cargo install --locked fit-vcs"
    mv -f "$staged" "$dir/fit"
    staged=

    echo "Installed $("$dir/fit" --version) to $dir/fit"
    check_path
    teach_agents
}

main
