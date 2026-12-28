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

# Not the agents of whoever runs this.
export HOME="$tmp/home"
unset CLAUDE_CONFIG_DIR CODEX_HOME
mkdir -p "$HOME/.claude" "$HOME/.codex"

PATH="$tmp/shim:$PATH" FIT_VERSION="$version" FIT_INSTALL_DIR="$tmp/bin" sh "$root/install.sh"
PATH="$tmp/bin:$PATH"
[ "$(fit --version)" = "fit $version" ]
for skills in .claude/skills .agents/skills; do
    grep -q "fit land" "$HOME/$skills/fit-vcs/SKILL.md"
done

export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.com
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.com
fit init "$tmp/repo"
cd "$tmp/repo"
fit spawn one
echo hello > ../repo.fit/one/hello.txt
(cd ../repo.fit/one && fit land -m "Add hello" --verify "test -f hello.txt")
[ "$(fit show main:hello.txt)" = hello ]
echo "Installed, and landed a tested commit"
