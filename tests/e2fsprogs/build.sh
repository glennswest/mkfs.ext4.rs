#!/bin/sh
# Build a pinned e2fsprogs release as the reference for the differential
# tests and the VM image (#28), so they do not depend on the release the
# build host happens to carry.
#
#   tests/e2fsprogs/build.sh 1.47.4 tmp/e2fsprogs-1.47.4
#   PATH="$PWD/tmp/e2fsprogs-1.47.4/sbin:$PATH" cargo test --test bigalloc_e2fsprogs ...
#   E2FSPROGS=tmp/e2fsprogs-1.47.4 tests/vm/build-image.sh tmp/ext4-verify.img
#
# The tarball comes from kernel.org and is checked against the SHA-256
# below, the one tytso's signed sha256sums.asc lists for it. Configured
# with --sysconfdir=/etc, mke2fs reads the host's /etc/mke2fs.conf as the
# host's own mke2fs does, so only the release changes between the two. Needs a C
# compiler, make, curl and xz; builds e2fsprogs' own libuuid and libblkid.
# Writes only under OUT.
set -eu

VERSION=${1:?usage: build.sh VERSION OUT}
OUT=${2:?usage: build.sh VERSION OUT}

case "$VERSION" in
1.47.4) SHA256=fd5bf388cbdbe006a3d3b318d983b2948382440acc85a87f1e7d108653e8db0b ;;
*) echo "build.sh: no pinned checksum for e2fsprogs $VERSION" >&2; exit 2 ;;
esac

if [ -x "$OUT/sbin/mke2fs" ] && "$OUT/sbin/mke2fs" -V 2>&1 | grep -q "mke2fs $VERSION "; then
    echo "e2fsprogs $VERSION already built in $OUT"
    exit 0
fi

for t in curl xz make sha256sum; do
    command -v "$t" >/dev/null || { echo "build.sh: $t not found" >&2; exit 2; }
done
command -v cc >/dev/null || command -v gcc >/dev/null || { echo "build.sh: no C compiler" >&2; exit 2; }

mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)
SRC="$OUT/src"
TAR="$OUT/e2fsprogs-$VERSION.tar.xz"
URL="https://mirrors.edge.kernel.org/pub/linux/kernel/people/tytso/e2fsprogs/v$VERSION/e2fsprogs-$VERSION.tar.xz"

if ! echo "$SHA256  $TAR" | sha256sum -c --status 2>/dev/null; then
    curl -fsSL --retry 3 -o "$TAR.part" "$URL"
    echo "$SHA256  $TAR.part" | sha256sum -c --status || {
        echo "build.sh: $URL does not match its pinned SHA-256" >&2
        rm -f "$TAR.part"
        exit 1
    }
    mv "$TAR.part" "$TAR"
fi

rm -rf "$SRC"
mkdir -p "$SRC"
xz -dc "$TAR" | tar -x -C "$SRC" --strip-components=1
cd "$SRC"
./configure --quiet --sysconfdir=/etc --disable-nls --disable-fuse2fs --disable-defrag \
    --disable-e2initrd-helper --enable-libuuid --enable-libblkid >"$OUT/configure.log" 2>&1 \
    || { tail -30 "$OUT/configure.log" >&2; exit 1; }
make -j"$(nproc 2>/dev/null || echo 4)" >"$OUT/make.log" 2>&1 \
    || { tail -40 "$OUT/make.log" >&2; exit 1; }

mkdir -p "$OUT/sbin"
for b in misc/mke2fs e2fsck/e2fsck debugfs/debugfs misc/dumpe2fs misc/tune2fs; do
    cp "$b" "$OUT/sbin/"
done
"$OUT/sbin/mke2fs" -V 2>&1 | head -1
