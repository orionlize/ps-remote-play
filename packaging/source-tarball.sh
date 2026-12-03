#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# The release's source: this repository at HEAD plus the parts of the
# chiaki-ng submodule the build needs, in one tarball that builds without
# git or network for the C side. Packages build from it, and it is the
# source AGPL section 6 asks to offer next to the binaries.
#
#   packaging/source-tarball.sh 0.1.0 dist/
#
# Writes dist/tether-ps5-0.1.0.tar.gz. Needs the submodules checked out:
#   git submodule update --init third_party/chiaki-ng
#   git -C third_party/chiaki-ng submodule update --init \
#       third-party/nanopb third-party/jerasure third-party/gf-complete
set -euo pipefail

version=${1:?usage: source-tarball.sh VERSION OUTDIR}
out=$(mkdir -p "${2:?usage: source-tarball.sh VERSION OUTDIR}" && cd "$2" && pwd)
name=tether-ps5-$version
root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

cd "$root"
git archive --format=tar --prefix="$name/" HEAD | tar -x -C "$work"
chiaki=third_party/chiaki-ng
git -C "$chiaki" archive --format=tar --prefix="$name/$chiaki/" HEAD | tar -x -C "$work"
for sub in third-party/nanopb third-party/jerasure third-party/gf-complete; do
    git -C "$chiaki/$sub" archive --format=tar --prefix="$name/$chiaki/$sub/" HEAD \
        | tar -x -C "$work"
done
# chiaki-sys builds only lib/ and three of third-party/: keep those, the
# build file it watches, and the licenses; drop the other front ends,
# artwork and docs.
find "$work/$name/$chiaki" -mindepth 1 -maxdepth 1 \
    ! -name lib ! -name third-party ! -name CMakeLists.txt \
    ! -name COPYING ! -name LICENSES ! -name README.md -exec rm -rf {} +
# client/build.rs shows this on 关于 and links to its source.
git log -1 --format='%h %cs' --abbrev=7 > "$work/$name/.source-commit"

# Reproducible: fixed order, owner and times (the commit's).
mtime=$(git log -1 --format=%cI)
tar --sort=name --owner=0 --group=0 --numeric-owner --mtime="$mtime" \
    -C "$work" -cf - "$name" | gzip -n -9 > "$out/$name.tar.gz"
echo "$out/$name.tar.gz"
