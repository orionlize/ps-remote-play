#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Builds the Arch packages inside a throwaway Arch Linux (x86_64) or Arch
# Linux ARM (aarch64) container, as root; the release workflow runs it as
#
#   docker run --rm -v "$PWD:/work" -w /work IMAGE \
#       packaging/arch/build-in-container.sh VERSION dist/tether-ps5-VERSION.tar.gz OUTDIR
#
# Leaves the packages, the PKGBUILD with its version and checksum, and its
# .SRCINFO (what the AUR wants) in OUTDIR.
set -euo pipefail

version=${1:?usage: build-in-container.sh VERSION TARBALL OUTDIR}
tarball=$(realpath "${2:?}")
out=$(mkdir -p "${3:?}" && realpath "$3")
here=$(dirname "$(realpath "$0")")

# pacman 7 drops to an unprivileged user to download, which some container
# runtimes do not allow.
grep -q '^DisableSandbox' /etc/pacman.conf \
    || sed -i '/^\[options\]/a DisableSandbox' /etc/pacman.conf
if grep -q '^ID=archarm' /etc/os-release; then
    # The Arch Linux ARM root file system: keys first, and no kernel to
    # upgrade (its hooks need /boot and modules a container lacks).
    pacman-key --init
    pacman-key --populate archlinuxarm
    pacman -Rdd --noconfirm linux-aarch64 linux-firmware 2>/dev/null || true
fi
pacman -Syu --noconfirm --needed base-devel

id builder &>/dev/null || useradd -m builder
echo 'builder ALL=(ALL) NOPASSWD: ALL' > /etc/sudoers.d/builder
build=/home/builder/build
rm -rf "$build" && mkdir -p "$build"
cp "$here/PKGBUILD" "$tarball" "$build/"
sum=$(sha256sum "$tarball" | cut -d' ' -f1)
sed -i -e "s/^_version=.*/_version=$version/" -e "s/^sha256sums=.*/sha256sums=('$sum')/" "$build/PKGBUILD"
chown -R builder: "$build"
# Cargo's downloads, kept between runs when the caller mounts a cache here.
export CARGO_HOME=${CARGO_HOME:-/home/builder/.cargo}
mkdir -p "$CARGO_HOME" && chown -R builder: "$CARGO_HOME"

sudo -u builder --preserve-env=CARGO_HOME bash -c "
    set -euo pipefail
    cd '$build'
    makepkg --syncdeps --noconfirm
    makepkg --printsrcinfo > .SRCINFO
"
# The packages, without makepkg's -debug ones.
find "$build" -maxdepth 1 -name '*.pkg.tar.*' ! -name '*-debug-*' -exec cp {} "$out/" \;
cp "$build/PKGBUILD" "$build/.SRCINFO" "$out/"
chown -R "$(stat -c %u:%g "$out/..")" "$out"
ls -l "$out"
