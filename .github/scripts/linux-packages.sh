#!/bin/sh
# Make a .deb and an .rpm of each Linux binary that needs nothing of the system.
#
#   linux-packages.sh <version> <directory with the packages>

set -eu

version=$1
dist=$(cd "$2" && pwd)
about="Version control for coding agents, on top of git"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

for arch in x86_64 aarch64; do
    name="fit-v$version-$arch-unknown-linux-musl"
    tar -xzf "$dist/$name.tar.gz" -C "$tmp"
    from="$tmp/$name"

    case "$arch" in x86_64) deb=amd64 ;; aarch64) deb=arm64 ;; esac
    root="$tmp/deb-$deb"
    install -D -m 755 "$from/fit" "$root/usr/bin/fit"
    install -D -m 644 "$from/LICENSE" "$root/usr/share/doc/fit-vcs/copyright"
    mkdir "$root/DEBIAN"
    cat > "$root/DEBIAN/control" <<CONTROL
Package: fit-vcs
Version: $version
Architecture: $deb
Maintainer: akacolf <akacolf@users.noreply.github.com>
Depends: curl
Recommends: openssh-client
Section: vcs
Priority: optional
Homepage: https://github.com/akacolf/fit
Description: $about
CONTROL
    dpkg-deb --root-owner-group --build "$root" "$dist/fit-vcs_${version}_$deb.deb"

    cat > "$tmp/fit.spec" <<SPEC
Name: fit-vcs
Version: $version
Release: 1
Summary: $about
License: MIT
URL: https://github.com/akacolf/fit
Requires: curl
Recommends: openssh-clients
AutoReqProv: no
%global debug_package %{nil}
%global __os_install_post %{nil}
%description
$about.
%install
install -D -m 755 $from/fit %{buildroot}/usr/bin/fit
install -D -m 644 $from/LICENSE %{buildroot}/usr/share/licenses/fit-vcs/LICENSE
%files
/usr/bin/fit
/usr/share/licenses/fit-vcs/LICENSE
SPEC
    rpmbuild -bb --quiet --target "$arch" --define "_topdir $tmp/rpm" "$tmp/fit.spec"
    cp "$tmp/rpm/RPMS/$arch/fit-vcs-$version-1.$arch.rpm" "$dist/"
done

cd "$dist"
for file in *.deb *.rpm; do
    sha256sum "$file" > "$file.sha256"
done
