#!/bin/busybox sh
# The init of the kernel-verification VM (#15), run as PID 1 from the
# initramfs tests/vm/build-image.sh makes. Everything here is the real
# kernel's: our mkfs-ext4 formats sparse image files in tmpfs, and the kernel
# loop-mounts them, writes, unmounts and remounts. Real e2fsck -fn (e2fsprogs,
# from the build box) and our fsck-ext4 -fn check each one as formatted and
# again after the kernel wrote to it.
#
# The check after the kernel's write is the one that counts: "mounts
# read-write" and "is writable" are different claims (stormblock#39), and only
# a completed write that leaves the filesystem consistent proves the second.
#
# Prints `VERIFY PASS` or `VERIFY FAIL <why>` on the serial console, then
# powers off. stormcentral's testhost boot watches for those lines.
/bin/busybox mount -t proc proc /proc
/bin/busybox --install -s /bin
export PATH=/bin:/sbin
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
mkdir -p /mnt /work
mount -t tmpfs -o size=90% tmpfs /work
echo 1 > /proc/sys/kernel/printk 2>/dev/null

say() { echo "EXT4-VERIFY: $*"; }
fail() {
    say "FAIL: $*"
    dmesg | grep -iE 'ext[234]|jbd2|loop|mmp' | tail -20 | sed 's/^/EXT4-VERIFY dmesg: /'
    [ -s /work/check.log ] && head -40 /work/check.log | sed 's/^/EXT4-VERIFY check: /'
    echo "VERIFY FAIL $*"
    sync; poweroff -f; sleep 30
}

say "kernel $(uname -r), $(cat /build-info 2>/dev/null)"
for m in $(cat /modules.order 2>/dev/null); do
    insmod "/modules/$m" || fail "insmod $m"
done
for t in ext2 ext3 ext4; do
    grep -qw $t /proc/filesystems || fail "the kernel has no $t"
done

check() { # image what — real e2fsck and ours, both read-only and forced
    e2fsck -fn "$1" >/work/check.log 2>&1 || fail "e2fsck -fn $2 (exit $?)"
    fsck-ext4 -fn "$1" >/work/check.log 2>&1 || fail "fsck-ext4 -fn $2 (exit $?)"
}

exercise() { # image type name — mount rw, write, unmount, check, remount ro
    local img=$1 type=$2 name=$3 i sum
    mount -t "$type" -o loop,rw "$img" /mnt 2>/work/err || fail "$name: mount: $(cat /work/err)"
    grep -q " /mnt $type rw" /proc/mounts || fail "$name: not mounted read-write"
    echo "hello from the kernel" > /mnt/probe.txt || fail "$name: write"
    mkdir -p /mnt/adir/sub && echo x > /mnt/adir/sub/f || fail "$name: mkdir"
    # Out of one directory block and into new inode-table blocks.
    i=0; while [ $i -lt 300 ]; do echo $i > /mnt/adir/file$i || break; i=$((i+1)); done
    [ $i -eq 300 ] || fail "$name: only $i of 300 files"
    rm /mnt/adir/file7 /mnt/adir/file150 || fail "$name: unlink"
    dd if=/dev/urandom of=/mnt/big.bin bs=1M count=4 2>/dev/null || fail "$name: 4 MiB write"
    sum=$(md5sum /mnt/big.bin | cut -d' ' -f1)
    sync
    umount /mnt || fail "$name: umount"
    check "$img" "$name: after the kernel wrote"
    mount -t "$type" -o loop,ro "$img" /mnt 2>/work/err || fail "$name: remount: $(cat /work/err)"
    [ "$(cat /mnt/probe.txt)" = "hello from the kernel" ] && [ -f /mnt/adir/file299 ] \
        && [ ! -e /mnt/adir/file7 ] && [ "$(md5sum /mnt/big.bin | cut -d' ' -f1)" = "$sum" ] \
        || fail "$name: read back"
    umount /mnt || fail "$name: umount after remount"
}

# #55: a mounted block target must be refused before either CLI writes. Use
# one disposable loop device so the test exercises the kernel's block-device
# claim, not a regular image file or a mount-table pathname comparison.
mounted_target_guard() {
    local img=/work/mount-guard.img loop mode
    truncate -s 32M "$img" || fail "mount guard: truncate"
    mkfs-ext4 -q --no-journal "$img" >/work/err 2>&1 || fail "mount guard: seed: $(cat /work/err)"
    loop=$(losetup -f) || fail "mount guard: no free loop device"
    losetup "$loop" "$img" || fail "mount guard: attach $loop"
    mount -t ext4 "$loop" /mnt || fail "mount guard: mount $loop"
    sync
    cp "$img" /work/mount-guard-before.img || fail "mount guard: snapshot"
    for mode in mkfs yes preen alias; do
        case "$mode" in
            mkfs) set -- mkfs-ext4 -q ;;
            yes) set -- fsck-ext4 -y ;;
            preen) set -- fsck-ext4 -p ;;
            alias) set -- fsck-ext4 -a ;;
        esac
        "$@" "$loop" >/work/err 2>&1 && fail "mount guard: $mode accepted mounted $loop"
        grep -q 'mounted or in use' /work/err || fail "mount guard: $mode error: $(cat /work/err)"
        sync
        cmp -s "$img" /work/mount-guard-before.img || fail "mount guard: $mode changed mounted filesystem"
    done
    umount /mnt || fail "mount guard: unmount"
    fsck-ext4 -y "$loop" >/work/err 2>&1 || fail "mount guard: unmounted fsck: $(cat /work/err)"
    mkfs-ext4 -q --no-journal "$loop" >/work/err 2>&1 || fail "mount guard: unmounted mkfs: $(cat /work/err)"
    fsck-ext4 -fn "$loop" >/work/err 2>&1 || fail "mount guard: unmounted check: $(cat /work/err)"
    losetup -d "$loop" || fail "mount guard: detach"
    for mode in mkfs yes preen; do
        case "$mode" in
            mkfs) set -- mkfs-ext4 ;;
            yes) set -- fsck-ext4 -y ;;
            preen) set -- fsck-ext4 -p ;;
        esac
        "$@" /work/no-such-block-target >/work/err 2>&1 && fail "mount guard: $mode opened missing target"
    done
    [ ! -e /work/no-such-block-target ] || fail "mount guard: created missing target"
    rm -f "$img" /work/mount-guard-before.img
    say "mount guard: mounted block target refused unchanged; unmounted mkfs and repair accepted; missing target refused"
}

mounted_target_guard

# #88: a filesystem too small to reserve descriptor blocks, grown online past
# 8 GiB, where the kernel runs out of its one descriptor block and turns to
# meta_bg (ext4_convert_meta_bg). With an empty inode 7 it logged "corrupted/
# inconsistent resize inode" and marked errors: the log must stay clean.
grow_tiny() { # size
    local img=/work/grow.img loop blocks i
    truncate -s "$1" "$img" || fail "grow $1: truncate"
    mkfs-ext4 -q -t ext4 -b 4096 "$img" >/work/err 2>&1 || fail "grow $1: mkfs: $(cat /work/err)"
    check "$img" "grow $1: as formatted"
    truncate -s 10G "$img" || fail "grow $1: truncate to 10G"
    loop=$(losetup -f) || fail "grow $1: no loop device"
    losetup "$loop" "$img" || fail "grow $1: attach"
    dmesg -c >/dev/null
    mount -t ext4 "$loop" /mnt || fail "grow $1: mount"
    echo "before the growth" > /mnt/before || fail "grow $1: first write"
    resize2fs "$loop" >/work/check.log 2>&1 || fail "grow $1: resize2fs exit $?"
    blocks=$(stat -f -c %b /mnt)
    [ "$blocks" -gt 2200000 ] || fail "grow $1: only $blocks blocks after the growth"
    dd if=/dev/urandom of=/mnt/after bs=1M count=32 2>/dev/null || fail "grow $1: write after"
    i=0; while [ $i -lt 100 ]; do echo $i > /mnt/f$i || fail "grow $1: file $i"; i=$((i+1)); done
    md5sum /mnt/after > /work/after.md5
    sync
    umount /mnt || fail "grow $1: unmount"
    mount -t ext4 "$loop" /mnt || fail "grow $1: remount"
    [ "$(cat /mnt/before)" = "before the growth" ] && md5sum -c /work/after.md5 >/dev/null 2>&1 \
        || fail "grow $1: read back"
    umount /mnt || fail "grow $1: second unmount"
    dmesg > /work/check.log
    grep -iE 'EXT4-fs (error|warning)|corrupt|inconsistent' /work/check.log && fail "grow $1: the kernel complained"
    grep -i 'EXT4-fs.*resized filesystem' /work/check.log | tail -1 | sed 's/^/EXT4-VERIFY kernel: /'
    e2fsck -fn "$loop" >/work/check.log 2>&1 || fail "grow $1: e2fsck -fn after the growth (exit $?)"
    losetup -d "$loop" || fail "grow $1: detach"
    rm -f "$img" /work/after.md5
    say "grow $1: grown online to 10 GiB ($blocks blocks), kernel log clean, e2fsck -fn clean, read back"
}

grow_tiny 1M
grow_tiny 4M
grow_tiny 16M

# name : size : kernel type : mkfs-ext4 options
for case in \
    "ext4-64m-nojournal:64M:ext4:-t ext4 --no-journal" \
    "ext4-256m:256M:ext4:-t ext4" \
    "ext4-16m-1k:16M:ext4:-t ext4 -b 1024 --no-journal" \
    "ext4-512m-4k-sector:512M:ext4:-t ext4 --sector-size 4096" \
    "ext3-256m:256M:ext3:-t ext3" \
    "ext2-256m:256M:ext2:-t ext2" \
    "ext3-64m-1k:64M:ext3:-t ext3 -b 1024" \
    "ext4-1g-mmp:1G:ext4:-t ext4 -O mmp" \
    "ext4-2g-meta_bg:2G:ext4:-t ext4 -O meta_bg,^resize_inode" \
    "ext4-1g-orphan_file:1G:ext4:-t ext4 -O orphan_file" \
    "ext4-1g-i128:1G:ext4:-t ext4 -I 128 -L kernel" \
    "ext4-64g-lazy:64G:ext4:-t ext4 --lazy-itable-init --zeroed-medium"
do
    name=${case%%:*}; rest=${case#*:}
    size=${rest%%:*}; rest=${rest#*:}
    type=${rest%%:*}; opts=${rest#*:}
    img=/work/$name.img
    rm -f "$img"; truncate -s "$size" "$img" || fail "$name: truncate"
    # shellcheck disable=SC2086
    mkfs-ext4 -q $opts "$img" >/work/err 2>&1 || fail "$name: mkfs-ext4: $(cat /work/err)"
    check "$img" "$name: as formatted"
    exercise "$img" "$type" "$name"
    say "$name ($size $opts): e2fsck and fsck-ext4 clean; mounted $type rw, written, both clean again, remounted and read back"
    rm -f "$img"
done

echo "VERIFY PASS"
sync; poweroff -f; sleep 30
