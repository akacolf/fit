#!/bin/sh
# Install a packaged build with install.sh and land something with it.
#
#   check-install.sh <version> <directory with the packages>
#
# curl is replaced, so install.sh takes the packages from the directory.

set -eu

version=$1
DIST=$(cd "$2" && pwd)
export DIST
root=$(cd "$(dirname "$0")/../.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

mkdir "$tmp/shim"
cat > "$tmp/shim/curl" <<'SHIM'
#!/bin/sh
set -eu
out=
while [ $# -gt 0 ]; do
    case "$1" in
        -o) out=$2; shift ;;
        https://*) url=$1 ;;
    esac
    shift
done
cp "$DIST/${url##*/}" "$out"
SHIM
chmod 755 "$tmp/shim/curl"

PATH="$tmp/shim:$PATH" FIT_VERSION="$version" FIT_INSTALL_DIR="$tmp/bin" sh "$root/install.sh"
PATH="$tmp/bin:$PATH"
[ "$(fit --version)" = "fit $version" ]

# Ubuntu 22.04 comes with git 2.34; there it is enough that the binary runs.
minor=$(git --version | cut -d . -f 2)
if [ "$minor" -lt 38 ]; then
    echo "The binary runs; git is too old for the rest"
    exit 0
fi

export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.com
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.com
git init -q -b main "$tmp/repo"
cd "$tmp/repo"
git commit -q --allow-empty -m start
fit spawn one
echo hello > ../repo.fit/one/hello.txt
(cd ../repo.fit/one && fit land -m "Add hello" --verify "test -f hello.txt")
[ "$(git show main:hello.txt)" = hello ]
echo "Installed, and landed a tested commit"
