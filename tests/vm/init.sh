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

# #58: reproduce the offline repair on a disposable block device, with a
# previously written file proving that the repaired volume still mounts.
superblock_checksum_repair() {
    local img=/work/checksum-repair.img loop rc
    truncate -s 256M "$img" || fail "checksum repair: truncate"
    mkfs-ext4 -q -b 4096 --no-journal "$img" >/work/err 2>&1 || fail "checksum repair: mkfs: $(cat /work/err)"
    loop=$(losetup -f) || fail "checksum repair: no loop device"
    losetup "$loop" "$img" || fail "checksum repair: attach"
    mount -t ext4 "$loop" /mnt || fail "checksum repair: first mount"
    echo 'persisted before repair' > /mnt/checksum-probe || fail "checksum repair: first write"
    sync
    umount /mnt || fail "checksum repair: first unmount"
    # s_state at 1024 + 0x3a; change its bytes without restamping s_checksum.
    printf '\000\000' | dd of="$loop" bs=1 seek=1082 conv=notrunc 2>/work/err \
        || fail "checksum repair: corrupt state: $(cat /work/err)"
    cp "$img" /work/checksum-before-no.img || fail "checksum repair: snapshot"
    fsck-ext4 -fn "$loop" >/work/check.log 2>&1
    rc=$?
    [ "$rc" -eq 4 ] || fail "checksum repair: -fn exit $rc"
    grep -q 'superblock checksum does not match' /work/check.log \
        || fail "checksum repair: -fn missed checksum"
    cmp -s "$img" /work/checksum-before-no.img || fail "checksum repair: -fn wrote"
    fsck-ext4 -fy "$loop" >/work/check.log 2>&1
    rc=$?
    [ "$rc" -eq 1 ] || fail "checksum repair: -fy exit $rc"
    grep -q 'FIXED \[pass 0\] superblock checksum' /work/check.log \
        || fail "checksum repair: -fy did not report checksum fix"
    fsck-ext4 -fn "$loop" >/work/check.log 2>&1 \
        || fail "checksum repair: final fsck: $(cat /work/check.log)"
    mount -t ext4 "$loop" /mnt || fail "checksum repair: second mount"
    [ "$(cat /mnt/checksum-probe)" = 'persisted before repair' ] \
        || fail "checksum repair: persisted file changed"
    umount /mnt || fail "checksum repair: second unmount"
    losetup -d "$loop" || fail "checksum repair: detach"
    rm -f "$img" /work/checksum-before-no.img
    say "checksum repair: -fn read-only, -fy fixed checksum, fsck clean, mounted file persisted"
}

superblock_checksum_repair

# #86: the primary group descriptors, then the primary superblock, zeroed
# under a volume with files on it. -fn must write nothing, -p must halt, and
# -fy must recover from a backup so both checkers are clean and the kernel
# mounts it and reads the files back.
damaged_primary_recovery() {
    local img=/work/backup.img loop rc part seek count sum
    truncate -s 256M "$img" || fail "backup recovery: truncate"
    mkfs-ext4 -q -b 1024 "$img" >/work/err 2>&1 || fail "backup recovery: mkfs: $(cat /work/err)"
    loop=$(losetup -f) || fail "backup recovery: no loop device"
    losetup "$loop" "$img" || fail "backup recovery: attach"
    mount -t ext4 "$loop" /mnt || fail "backup recovery: first mount"
    dd if=/dev/urandom of=/mnt/proof bs=64k count=40 2>/dev/null || fail "backup recovery: write"
    mkdir /mnt/dir && echo kept > /mnt/dir/small || fail "backup recovery: mkdir"
    sum=$(md5sum /mnt/proof | cut -d' ' -f1)
    sync
    umount /mnt || fail "backup recovery: first unmount"
    for part in descriptors superblock; do
        case "$part" in
            descriptors) seek=2048; count=64 ;;
            superblock) seek=1024; count=1024 ;;
        esac
        dd if=/dev/zero of="$loop" bs=1 seek=$seek count=$count conv=notrunc 2>/work/err \
            || fail "backup recovery: damage $part: $(cat /work/err)"
        sync
        cp "$img" /work/backup-before.img || fail "backup recovery: snapshot"
        fsck-ext4 -fn "$loop" >/work/check.log 2>&1
        rc=$?
        [ "$rc" -eq 4 ] || fail "backup recovery: $part: -fn exit $rc"
        grep -q 'using the backup at block 8193' /work/check.log || fail "backup recovery: $part: -fn used no backup"
        cmp -s "$img" /work/backup-before.img || fail "backup recovery: $part: -fn wrote"
        fsck-ext4 -p "$loop" >/work/check.log 2>&1
        rc=$?
        [ "$rc" -ge 4 ] || fail "backup recovery: $part: -p exit $rc"
        fsck-ext4 -fy "$loop" >/work/check.log 2>&1
        rc=$?
        [ "$rc" -eq 1 ] || fail "backup recovery: $part: -fy exit $rc"
        sync
        check "$loop" "backup recovery: $part"
        mount -t ext4 "$loop" /mnt 2>/work/err || fail "backup recovery: $part: mount: $(cat /work/err)"
        [ "$(md5sum /mnt/proof | cut -d' ' -f1)" = "$sum" ] && [ "$(cat /mnt/dir/small)" = kept ] \
            || fail "backup recovery: $part: files changed"
        echo "after $part" > "/mnt/after-$part" || fail "backup recovery: $part: write after repair"
        umount /mnt || fail "backup recovery: $part: unmount"
        check "$loop" "backup recovery: $part: after the kernel wrote"
    done
    losetup -d "$loop" || fail "backup recovery: detach"
    rm -f "$img" /work/backup-before.img
    say "backup recovery: descriptors, then superblock, zeroed: recovered by -fy, both checkers clean, files read back"
}

damaged_primary_recovery

# #32: an orphan file block without its magic is what the kernel refuses at
# mount (ext4_init_orphan_info). fsck-ext4 -fn must find it and write nothing;
# -fy must rewrite it so the kernel mounts and a file written before reads back.
orphan_block_repair() {
    local img=/work/orphan-repair.img loop rc off blk
    truncate -s 32M "$img" || fail "orphan repair: truncate"
    mkfs-ext4 -q -b 4096 -O orphan_file "$img" >/work/err 2>&1 || fail "orphan repair: mkfs: $(cat /work/err)"
    loop=$(losetup -f) || fail "orphan repair: no loop device"
    losetup "$loop" "$img" || fail "orphan repair: attach"
    mount -t ext4 "$loop" /mnt || fail "orphan repair: first mount"
    echo 'persisted before orphan repair' > /mnt/orphan-probe || fail "orphan repair: first write"
    sync
    umount /mnt || fail "orphan repair: first unmount"
    # The first block whose last-but-one word is EXT4_ORPHAN_BLOCK_MAGIC.
    off=$(od -A d -t x4 -v -w4096 "$loop" | awk '$(NF-1) == "0b10ca04" { print $1 + 0; exit }')
    [ -n "$off" ] || fail "orphan repair: no orphan file block found"
    blk=$((off / 4096))
    printf '\000\000\000\000' | dd of="$loop" bs=1 seek=$((off + 4088)) conv=notrunc 2>/work/err \
        || fail "orphan repair: corrupt block $blk: $(cat /work/err)"
    sync
    if mount -t ext4 "$loop" /mnt 2>/work/err; then
        umount /mnt
        say "orphan repair: note: this kernel mounted the corrupt orphan block"
    fi
    cp "$img" /work/orphan-before-no.img || fail "orphan repair: snapshot"
    fsck-ext4 -fn "$loop" >/work/check.log 2>&1
    rc=$?
    [ "$rc" -eq 4 ] || fail "orphan repair: -fn exit $rc"
    grep -q "orphan file block $blk has no orphan block magic" /work/check.log \
        || fail "orphan repair: -fn missed block $blk"
    cmp -s "$img" /work/orphan-before-no.img || fail "orphan repair: -fn wrote"
    fsck-ext4 -fy "$loop" >/work/check.log 2>&1
    rc=$?
    [ "$rc" -eq 1 ] || fail "orphan repair: -fy exit $rc"
    grep -q "FIXED \[pass 0\] orphan file block $blk" /work/check.log \
        || fail "orphan repair: -fy did not report the fix"
    fsck-ext4 -fn "$loop" >/work/check.log 2>&1 || fail "orphan repair: fsck-ext4 after repair"
    e2fsck -fn "$loop" >/work/check.log 2>&1 || fail "orphan repair: e2fsck after repair"
    mount -t ext4 "$loop" /mnt 2>/work/err || fail "orphan repair: mount after repair: $(cat /work/err)"
    [ "$(cat /mnt/orphan-probe)" = 'persisted before orphan repair' ] \
        || fail "orphan repair: persisted file changed"
    umount /mnt || fail "orphan repair: second unmount"
    losetup -d "$loop" || fail "orphan repair: detach"
    rm -f "$img" /work/orphan-before-no.img
    say "orphan repair: block $blk found by -fn without a write, rewritten by -fy, both checkers clean, mounted file persisted"
}

orphan_block_repair

# #35: one xattr block shared by several inodes (h_refcount > 1), made by the
# kernel's mbcache, as the fedora golden carries them (stormblock#293).
# mke2fs -d 1.47.3 gives every file its own block, so the kernel makes these.
xattr_block_sharing() {
    local img=/work/xattr-share.img v f free1 free2
    command -v setfattr >/dev/null 2>&1 || { say "xattr sharing: busybox has no setfattr, skipped"; return; }
    truncate -s 32M "$img" || fail "xattr sharing: truncate"
    mkfs-ext4 -q -b 1024 "$img" >/work/err 2>&1 || fail "xattr sharing: mkfs: $(cat /work/err)"
    mount -t ext4 -o loop "$img" /mnt || fail "xattr sharing: mount"
    v=$(printf '%0300d' 0 | tr 0 v)
    for f in a b c d; do echo "$f" > /mnt/$f || fail "xattr sharing: create $f"; done
    setfattr -n user.big -v "$v" /mnt/a || fail "xattr sharing: setfattr a"
    sync; free1=$(stat -f -c %f /mnt)
    for f in b c d; do setfattr -n user.big -v "$v" /mnt/$f || fail "xattr sharing: setfattr $f"; done
    sync; free2=$(stat -f -c %f /mnt)
    [ "$free1" = "$free2" ] || fail "xattr sharing: the kernel did not share the block ($free1 -> $free2 free)"
    umount /mnt || fail "xattr sharing: unmount"
    check "$img" "xattr sharing: one block on four inodes"
    mount -t ext4 -o loop "$img" /mnt || fail "xattr sharing: remount"
    rm /mnt/a /mnt/b || fail "xattr sharing: unlink"
    umount /mnt || fail "xattr sharing: second unmount"
    check "$img" "xattr sharing: refcount down to two"
    rm -f "$img"
    say "xattr sharing: one kernel-shared xattr block on four inodes, then two; e2fsck and fsck-ext4 clean"
}

xattr_block_sharing

# #21: fast commits the kernel wrote, replayed. After one full commit the
# files below are fsynced with a long commit interval, so they reach the
# journal only as fast commits; the image copied while mounted is what a
# crash leaves. One copy is replayed by e2fsck -fy, one by fsck-ext4 -fy:
# both must check clean, agree outside the superblock, and ours must mount
# with every file read back.
fast_commit_replay() {
    local img=/work/fc.img crash=/work/fc-crash.img theirs=/work/fc-theirs.img loop rc i n
    truncate -s 64M "$img" || fail "fast commit: truncate"
    mkfs-ext4 -q -t ext4 -b 4096 -O fast_commit "$img" >/work/err 2>&1 || fail "fast commit: mkfs: $(cat /work/err)"
    loop=$(losetup -f) || fail "fast commit: no loop device"
    losetup "$loop" "$img" || fail "fast commit: attach"
    mount -t ext4 -o commit=600 "$loop" /mnt 2>/work/err || fail "fast commit: mount: $(cat /work/err)"
    echo base > /mnt/base || fail "fast commit: base write"
    sync
    for i in 1 2 3 4 5 6 7 8; do
        echo "fast commit $i" | dd of=/mnt/fc$i conv=fsync 2>/dev/null || fail "fast commit: fsync fc$i"
    done
    dd if=/dev/urandom of=/mnt/fcdata bs=64k count=4 conv=fsync 2>/dev/null || fail "fast commit: fsync fcdata"
    md5sum /mnt/fcdata > /work/fcdata.md5
    cp "$img" "$crash" || fail "fast commit: snapshot"
    umount /mnt || fail "fast commit: unmount"
    losetup -d "$loop" || fail "fast commit: detach"
    cp "$crash" "$theirs" || fail "fast commit: copy"
    e2fsck -fy "$theirs" >/work/check.log 2>&1
    rc=$?
    [ "$rc" -le 1 ] || fail "fast commit: e2fsck -fy exit $rc"
    fsck-ext4 -fy "$crash" >/work/check.log 2>&1
    rc=$?
    [ "$rc" -le 1 ] || fail "fast commit: fsck-ext4 -fy exit $rc"
    grep -q "fast commit records" /work/check.log \
        || fail "fast commit: the kernel left no fast commits to replay"
    check "$theirs" "fast commit: e2fsck's replay"
    check "$crash" "fast commit: our replay"
    # Bytes 1025-2048 are the primary superblock (check times, counts).
    n=$(cmp -l "$theirs" "$crash" | awk '$1 <= 1024 || $1 > 2048' | wc -l)
    [ "$n" -eq 0 ] || fail "fast commit: $n bytes differ from e2fsck's replay outside the superblock"
    mount -t ext4 -o loop,ro "$crash" /mnt 2>/work/err || fail "fast commit: mount replayed: $(cat /work/err)"
    for i in 1 2 3 4 5 6 7 8; do
        [ "$(cat /mnt/fc$i)" = "fast commit $i" ] || fail "fast commit: fc$i lost"
    done
    md5sum -c -s /work/fcdata.md5 || fail "fast commit: fcdata differs"
    umount /mnt || fail "fast commit: unmount replayed"
    rm -f "$img" "$crash" "$theirs"
    say "fast commit: kernel fast commits replayed by fsck-ext4 -fy as by e2fsck -fy; both clean, files read back"
}

fast_commit_replay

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
    check "$loop" "grow $1: after the growth"
    losetup -d "$loop" || fail "grow $1: detach"
    rm -f "$img" /work/after.md5
    say "grow $1: grown online to 10 GiB ($blocks blocks), kernel log clean, both checkers clean, read back"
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
    "ext4-64g-lazy:64G:ext4:-t ext4 --lazy-itable-init --zeroed-medium" \
    "ext4-2g-bigalloc:2G:ext4:-t ext4 -O bigalloc --zeroed-medium" \
    "ext4-6g-bigalloc-16k:6G:ext4:-t ext4 -O bigalloc -C 16K --zeroed-medium"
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
