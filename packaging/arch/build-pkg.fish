#!/usr/bin/env fish
# Builds the Arch package (dvrctl-<version>-1-x86_64.pkg.tar.zst) from the current git commit.
# Usage:  fish packaging/arch/build-pkg.fish            build the .zst
#         fish packaging/arch/build-pkg.fish --nocheck  skip the tests
#         fish packaging/arch/build-pkg.fish -si        build and install it with pacman
# Extra arguments are passed to makepkg.

set -l here (path resolve (status dirname))
set -l root (path resolve $here/../..)
cd $root; or exit 1

# The package is built from the commit (git archive): uncommitted changes are NOT included.
set -l dirty (git status --porcelain)
if test -n "$dirty"
    echo "Warning: you have uncommitted changes; the package uses the last commit ("(git rev-parse --short HEAD)")."
end

# Version from the workspace Cargo.toml ([workspace.package] version = "...").
set -l pkgver (string match -rg '^version = "(.+)"' <Cargo.toml)[1]
if test -z "$pkgver"
    echo "Could not read the version from Cargo.toml"
    exit 1
end
sed -i "s/^pkgver=.*/pkgver=$pkgver/" $here/PKGBUILD

rm -f $here/dvrctl-*.tar.gz
git archive --format=tar.gz --prefix=dvrctl-$pkgver/ -o $here/dvrctl-$pkgver.tar.gz HEAD; or exit 1

cd $here
makepkg -f --cleanbuild $argv; or exit 1

set -l pkg (path filter $here/dvrctl-$pkgver-*.pkg.tar.zst)
echo
echo "Package: $pkg"
echo "Install it with:  sudo pacman -U $pkg"
