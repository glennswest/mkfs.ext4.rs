# mkfs-ext4

Async, parallel **ext2 / ext3 / ext4** formatter and checker in pure Rust.

A from-scratch reimplementation of `mke2fs` and `e2fsck`, written from the ext4
on-disk specification and then held to real `mke2fs` output: a comparison tool
finds every difference between the two filesystems, and the
[e2fsprogs](https://github.com/tytso/e2fsprogs) source is consulted at those
specific points to establish *why* the difference exists.

## Using it

Not on crates.io; take it by git, pinned to a tag so builds are reproducible:

```toml
[dependencies]
mkfs-ext4 = { git = "https://github.com/glennswest/mkfs.ext4.rs", tag = "v5.1.1", default-features = false, features = ["std"] }
```

| Feature | Default | What it brings |
|---|---|---|
| `std` | yes | the async formatter, checker, `Filesystem`, block cache and device layer |
| `cli` | yes | the `mkfs-ext4` / `fsck-ext4` binaries (implies `std`) |
| *(neither)* | — | the `no_std` core: `structs`, `layout`, `csum`, `features`, `params`, `journal`, `bytes` and the synchronous `read` path |

A library consumer turns `cli` off and asks for `std` explicitly, as above.
Since 2.0.0, `default-features = false` alone leaves only the `no_std` core.

```rust
use mkfs_ext4::{format, FileDevice, Params, Profile};

let dev = FileDevice::open("/dev/sdb1").await?;
let report = format(&dev, &Params::new(Profile::Ext4).label("data")).await?;
println!("{} blocks, {} inodes", report.blocks_count, report.inodes_count);
```

### Reading without a runtime

The `read` module is a synchronous, read-only path over the same on-disk
structures, and it builds with neither feature, for a UEFI driver loading a
kernel before any runtime exists. You implement `BlockReader::read_at`, and a
failed read returns `ReadError::new(status)` carrying the device's own status
word (an `EFI_STATUS` or an errno). That status comes back, together with the
offset, in `Error::DeviceRead`.

```rust
use mkfs_ext4::{BlockReader, Ext4};

let fs = Ext4::open(&dev)?;
let kernel = fs.read_file(&dev, "/vmlinuz")?;
```

### Command line

`cargo install --git https://github.com/glennswest/mkfs.ext4.rs --tag v5.1.1`
builds `mkfs-ext4` and `fsck-ext4` (Rust 1.85 or later). Rust does not allow a `.` in a binary name,
so to have `mkfs -t ext4` / `fsck -t ext4` dispatch to them, install them as
`mkfs.ext4` and `fsck.ext4`.

- `mkfs-ext4 [options] DEVICE [BLOCKS]`: `BLOCKS` is the filesystem's size
  as `mke2fs` reads it — blocks of the `-b` size (1 KiB without `-b`), or
  with a `s`/`K`/`M`/`G`/`T` suffix, decimal or `0x` — no larger than a block
  device; the bytes past it are not touched. Defaults to the whole device,
  rounded down to whole pages as `mke2fs` rounds it. A regular file that
  does not exist is created at `BLOCKS` (`Creating regular file`), and one
  shorter than `BLOCKS` is grown; without `BLOCKS` a missing file is
  refused. Options are read as `mke2fs` reads them (#63): `-b` and `-i` take
  `k`/`m`/`g` suffixes, `-O` may be repeated and its list is read as e2p
  reads it (any case, `+`/`-`/`^`, `none`/`clear`, blanks as separators),
  `-T` takes `mke2fs.conf`'s usage types (`small`, `floppy`, `big`, `huge`,
  `news`, `largefile`, `largefile4`, `hurd`), `-j` adds the default journal,
  `-J size=MiB` or `-J BLOCKS` sizes it (bounded as `mke2fs` bounds it),
  `-E` takes `lazy_itable_init`, `lazy_journal_init`,
  `assume_storage_prezeroed`, `discard`/`nodiscard`, `first_meta_bg`,
  `mmp_update_interval` and `hash_seed`; `-F`, `-v`, `-D` and `-K` are
  accepted, `-e continue` and `-r 1` too; `-c`, `-l`, `-d`, `-M`, `-o`, `-S`
  and `-z` are refused by name. A usage error exits 1, as `mke2fs`.
  `--e2fsprogs 1.47.3` reproduces that release's output (the default is
  1.47.4; they differ in the orphan file's size). `-t ext2|ext3|ext4` (default
  `ext4`), `-b` block size, `--sector-size`, `-I` inode size, `-N` inode
  count, `-i` bytes per inode, `-m` reserved percent (default 5), `-L` label,
  `-U` UUID, `-O` features in `mke2fs -O` syntax (`^feature` clears a
  feature; `sparse_super2` keeps backups in group 1 and the last group
  only, `s_backup_bgs` as `mke2fs` sets it; `fast_commit` adds `mke2fs`'s
  fast-commit area, a 64th of the default journal, after the log), `-g` blocks per group, `-G` flex_bg size, `-J` journal blocks (0
  means no journal), `--no-journal`, `--lazy-itable-init` (only the part of
  each inode table in use is written, as `mke2fs -E lazy_itable_init=1`;
  without `metadata_csum` or `uninit_bg` that is the whole table), `--zeroed-medium`
  (the device already reads back as zeros, so the inode tables and journal
  body are not written), `--mkfs-time` for reproducible images,
  `--mmp-update-interval` (implies `-O mmp`), `-n` dry run (opens the target
  read-only, or not at all for a file that does not exist yet) and `-q`
  quiet.
  On Linux, a real format holds an exclusive open of a block target; a mounted
  or otherwise claimed block device is refused before any write. A missing or
  inaccessible target is refused as well. `-n` only reads the target.
- `fsck-ext4 [-n|-y|-p|-a] [-f] [-v] [-t] [-C fd] [-b block [-B size]] DEVICE`: `-n` (the
  default) reports and changes nothing, and `-y` repairs. `-p` (or `-a`)
  preens, as `fsck -A` and `systemd-fsck` run it at boot: it repairs without
  asking what `e2fsck -p` does (`e2fsck`'s `PR_PREEN_OK` problems; here link
  counts, bitmaps, free counts and descriptor checksums), and on anything else it repairs nothing,
  marks the superblock as having errors, prints (on stderr) `DEVICE: UNEXPECTED
  INCONSISTENCY; RUN fsck MANUALLY.` and exits 4. As with `e2fsck`, a
  filesystem that is clean and not due for a check is skipped (`DEVICE: clean,
  N/M files, A/B blocks`) unless `-f` is given; `-y` or `-p` alone does not
  force it. A check falls due for `e2fsck`'s reasons — errors recorded or
  found in the superblock and descriptors, not cleanly unmounted, the backup
  superblock differs (when repairing), the mount count or check interval
  reached — and, on a read-only check, for a journal that needs recovery or
  orphans still to release (`e2fsck -n` calls those clean); `fsck-ext4`
  then prints `DEVICE <reason>, check forced.` before the passes run.
  `tests/fsck_cli.rs` runs each of these command lines beside real `e2fsck`
  (#18). They agree on usage (16), mode conflicts (8), a clean filesystem
  (0), a preened link count (1) and a preen halt (4, `s_state` errors). They
  differ, on record: `-h`/`--help`/`--version` (ours 0, `e2fsck` 16); no mode
  without a terminal (ours checks read-only, `e2fsck` exits 8); a bad
  descriptor checksum (`e2fsck` 1.47.3 exits 0 after restamping it, and 0
  for `-n`; ours 1, and 4 for `-n`).
  With `metadata_csum`, `-y` repairs a primary superblock checksum mismatch
  after a checksum-valid backup confirms the filesystem identity and layout;
  a missing or mismatched backup leaves the primary unchanged and exits 4.
  `-n` reports the mismatch without writing. A serious finding does not
  promise that `-y` can repair it.

  **A damaged primary is recovered from a backup** (#86), as `e2fsck` does.
  When a group descriptor's bitmaps or inode table cannot be where it says
  (`ext2fs_check_desc`), or the primary superblock does not open, `-y` and `-n`
  go on from a backup superblock and the descriptors after it: `group
  descriptors look bad (…); using the backup at block N`, or `superblock
  invalid (…)`. The backup must be sound (checksums, descriptors) and describe
  the same filesystem as a primary that still opens; they are tried in order.
  A repair writes only when every inode and block in use was found that way.
  Otherwise, or with no such backup, no repair is written and the exit is 4.
  Such a descriptor is never restamped where it is: before #86 (5.1.1 and
  earlier) `-y` did that, and `e2fsck` then lost every file. `-p` halts on bad
  descriptors with 4 and on a lost superblock with 8. `-b BLOCK` names the
  backup to use, and `-B SIZE` its block size.

  Before anything else, a check that may write (`-y`, `-p`) does what
  `e2fsck` does first: it **replays the journal** (`DEVICE: recovering
  journal: …`) — every JBD2 tag layout, revokes, csum v2/v3, then the
  fast-commit log after it as `e2fsck`'s `ext4_fc_replay` does (#21) — and **releases
  orphan inodes** from the `s_last_orphan` chain and the orphan file
  (`DEVICE: Clearing orphaned inode N (uid=…, gid=…, mode=…, size=…)`, or
  `Truncating` for one still linked). Neither counts as a correction, so on
  its own the exit is 0, as with `e2fsck`. A full check also reads every orphan
  file block: one without the orphan block magic or with a stale checksum
  (the kernel refuses to mount it) is reported, and `-y` rewrites it empty
  (#32); `-p` stops on it. `-n` skips the replay with
  `e2fsck`'s warning and checks the metadata as it stands. A journal that
  needs recovery but cannot be replayed here — external, or a journal
  superblock this checker does not understand — is an error, and
  then nothing is written at all, since the kernel's replay at the next mount
  would undo any repair; mount and unmount it, or use `e2fsck`. A
  repairing check records itself the way `e2fsck` does (`s_state`,
  `s_lastcheck`, `s_mnt_count`). `-t` prints the time taken. `-C fd` is
  accepted and ignored: this checker reports no progress.

  On Linux, `-y` and `-p`/`-a` hold an exclusive open of a block target for
  the full check. A mounted or otherwise claimed block device is refused
  before journal replay or any repair write. Read-only checks keep their
  normal open behavior.

  Exit codes follow `e2fsck`: 0 clean, 1 errors corrected, 4 errors left
  uncorrected, 8 operational error, or more than one of `-p`/`-a`, `-n` and
  `-y` (`e2fsck`'s "Only one of the options -p/-a, -n or -y may be
  specified."), 16 usage error. `e2fsck`'s flags this checker cannot honour —
  `-c`, `-D`, `-E`, `-j`, `-k`, `-l`, `-L` and `-z`, and `-B` without `-b` —
  are refused by name with 16. `-r`, `-d`, `-F`, `-I` and `-P` are accepted and change
  nothing here, as they change nothing `e2fsck` writes. `-n` opens the target
  read-only. An unknown flag or a missing
  device is 16 as well, never 2 (to an `e2fsck` caller, "errors corrected,
  reboot").

  In the library, `FsckOptions::check_only()` is `e2fsck -n` and skips a
  clean filesystem; `.force(true)` makes it `-fn`. `FsckOptions::repair()` is
  `-fy`, and `FsckOptions::preen()` is `-p`. `fsck::check_backup` is `-b`. `FsckReport::scope` says whether
  the passes ran and why, and `FsckReport::preen_halted` that a preen stopped.
  The replay and the orphans are in `FsckReport::notes()`; `recovery` and
  `orphan` are public modules for a caller that wants either on its own.

  Pass 1 accounts for each inode's extended-attribute block (`i_file_acl`)
  as `e2fsck`'s `check_ext_attr` does: it counts in the `i_blocks` of every
  inode that points at it, is in use once however many inodes share it
  (`h_refcount`, as `mkfs.ext4 -d` shares identical attribute sets), and is
  checked for its magic, `h_blocks` and checksum; a reference count that
  disagrees with the inodes found is reported, and a repair sets it to them
  and restamps the block's checksum (`e2fsck`'s `adjust_extattr_refcount`).
  Before #25 (4.1.1 and
  earlier) the block was not counted, so any filesystem with attributes
  spilled out of the inode (SELinux labels, ACLs) reported `i-blocks-wrong`
  and bitmap differences that `e2fsck` does not.

  Pass 3 walks the tree from the root through ordinary names only; a
  directory's own `..` is a claim checked against the directory that lists
  it (`parent-mismatch`), never a way in. A directory whose name is gone is
  `disconnected-directory`, and its link count is left alone (this checker
  does not reconnect to `lost+found`). A repair frees nothing pass 1 could
  not see: when a block map cannot be walked, or inodes go unread on a
  descriptor that failed its checksum, the bitmaps and free counts are
  reported and left as they are; when a directory block cannot be read, no
  link count is set from the names that were (#42).

  `Filesystem::flush_group_descs` (what fio-ext4's flush, orphan release and
  repair write descriptors with) puts each descriptor block where
  `ext2fs_flush2` does: the classic table after every superblock copy, and
  under meta_bg each meta block group's block in that group's first, second
  and last group. Before #33 (4.1.2 and earlier) it wrote the whole table
  after every superblock copy under meta_bg too, over bitmaps and inode
  tables: any meta_bg filesystem with more than one descriptor block — all
  of them past ~192 TiB at 4 KiB blocks — was damaged by its first flush.

  The synchronous `read::Ext4` finds a group's descriptor the same way, through
  `Superblock::descriptor_block_loc` (`ext2fs_descriptor_block_loc2`), which
  `Filesystem` now shares. Before #44 (5.1.0 and earlier) it read every
  descriptor from a contiguous table after group 0, so on a meta_bg image an
  inode in any group past the first meta block group was looked up through
  bitmap or inode-table bytes taken for a descriptor.

  `mmp::acquire` takes a filesystem formatted with `-O mmp` by the protocol
  of `ext2fs_mmp_start` (wait, stamp a random sequence, wait, confirm) and
  returns an `MmpLease`, or a refusal naming the holder. The holder calls
  `MmpLease::heartbeat` within the check interval and `release` when done.
  Both read the MMP block first, as the kernel's `kmmpd` and
  `ext2fs_mmp_update2` / `ext2fs_mmp_stop` do, and write only if it still
  holds exactly what the lease last wrote; otherwise another host has taken
  the filesystem over, nothing is written, and the answer is
  `MmpRefusal::Lost`: stop writing. A heartbeat advances the sequence (a
  checker's stays `SEQ_FSCK`). Before #40 (4.1.3 and earlier) both wrote
  blindly and a heartbeat rewrote the same sequence, so a holder that paused
  past another host's takeover overwrote the new claim, or marked the new
  holder's live filesystem clean, on resuming.

  The skip, preening and this command line arrived in 4.0.0 (a breaking
  change: `FsckReport` gains `scope` and `preen_halted`, `FsckOptions` gains
  `preen`). At tag `v3.0.0`, `-f` and `FsckOptions::force` are accepted but
  not read, every check runs every pass, and the command line is only
  `-n -y -f -v`, with clap's exit 2 for anything else: don't put that
  release's `fsck.ext4` in a boot path.

## Sector size

The block size is never smaller than the device's logical sector, exactly as
`mke2fs` does it — so the same 256 MiB filesystem is **1 KiB-block on a
512-byte-sector device and 4 KiB-block on a 4 KiB one**. Getting this wrong
produces a filesystem that cannot be written a block at a time.

`FileDevice` asks the kernel. If you implement `BlockDevice` over your own
storage, report it:

```rust
impl BlockDevice for MyVolume {
    fn logical_sector_size(&self) -> u32 { 4096 }
    // …
}
```

Or state it per-format. The device's own sector is a floor: `Params` can
raise it — an image built in a file for a 4 KiB-sector drive — but never lower
it, because a block smaller than the device's sector cannot be written at all.
`mke2fs` refuses a block below the logical sector for the same reason.

```rust
Params::new(Profile::Ext4).sector_size(4096)
```

The sector is also the smallest I/O a device has to accept, and a device that
enforces its logical block — a stormblock thin volume, an NVMe namespace
formatted at 4 KiB — answers `EINVAL` to anything smaller. A loop device hides
that behind a kernel read-modify-write; nothing else does. So **every read and
write this crate issues is a whole filesystem block at a block boundary**: the
formatter writes block 0 as boot area plus superblock in one piece and gathers
the reserved inodes into their inode-table blocks, and `Filesystem` reads and
writes the block an inode or the superblock lives in. A block is never smaller
than a sector, so alignment follows. `MemDevice::strict` refuses unaligned I/O
the way a real device does, and the `strict_sector` tests format, check and
write on it.

Drives report one of two logical sector sizes, and both are covered. What we
choose, measured against `mke2fs` 1.47.3 on real loop devices of each:

| logical sector | 16 M | 64 M | 512 M | 1 G | 8 G | 64 G |
|---|---|---|---|---|---|---|
| **512** | 1024 | 1024 | 4096 | 4096 | 4096 | 4096 |
| **4096** | 4096 | 4096 | 4096 | 4096 | 4096 | 4096 |

Identical in every cell to what `mke2fs` chooses. The bottom-left corner is the
one that matters: on a 4 KiB-sector drive a small volume gets 4 KiB blocks and
not the 1 KiB its size class would otherwise call for. A 512-byte sector is a
floor, not a block size — every block size from 1024 up works on such a device,
and all of them pass `e2fsck`, a kernel mount, a write and a second `e2fsck`.

Note that a 512-*byte block* is not a thing ext2/3/4 can express:
`s_log_block_size` is an exponent above 1024, so 1024 is the format's floor.
`mke2fs -b 512` refuses for the same reason.

## Write amplification and the block cache

A write-heavy consumer — `fio-ext4` streaming a file into a volume — re-reads
and re-writes the same metadata blocks (bitmap, inode table, extent nodes,
group descriptor, superblock) for every few KiB of payload. Measured over
NVMe/TCP that reached ~1065x write amplification: ~55.9 GB of device writes to
place a 55 MB file (#4), with the device itself never the limiter.

`CachedDevice` is the fix at the `BlockDevice` seam — a bounded write-back
block cache any consumer can wrap around its device:

```rust
use mkfs_ext4::{CachedDevice, BlockDevice};

let dev = CachedDevice::new(my_volume)   // 4 KiB blocks, 32 MiB by default
    .with_block_size(4096)
    .with_capacity(64 << 20);
// … reads hit the cache, writes become dirty blocks …
dev.flush().await?;                      // write-back, coalesced, then inner flush
```

Hot metadata settles to one read on first touch and one write per `flush()`;
streamed data reaches the device as large coalesced writes. It is write-back:
between flushes the device does not have the dirty blocks, so wrap only a
device whose consumer treats a torn build as discard-and-rebuild and flushes
at its sync points. `stats()` reports what actually reached the device.

## Why

Two properties the C tools cannot offer a Rust storage engine:

- **Async and parallel.** `BlockDevice` takes `&self`, so a single format fans
  out across block groups, and many formats run concurrently. A storage engine
  provisioning volumes formats them all at once, not one after another.
  `Params::concurrency(n)` bounds the groups in flight in one format. The
  default is twice the available parallelism, capped at 64.
- **Memory that does not grow with the filesystem.** A format streams: each
  group's bitmaps are built, written and dropped, and the descriptor table is
  written 256 descriptor blocks at a time. What a format holds is about the
  concurrency × two blocks plus 1 MiB of descriptors (at 4 KiB blocks), for
  1 GiB or 1 PiB alike ([#10](https://github.com/glennswest/mkfs.ext4.rs/issues/10)).
  `examples/formatscale.rs` measures it on a sparse in-memory device. Peak
  RSS less the metadata the device stores was 20 MiB at 256 TiB (it was
  17.6 GiB) and 71 MiB at 1 PiB, which now formats in 149 s. Most of the
  growth is the test device's own page index.
  `fsck` holds its block map as runs of used blocks, as `e2fsck`'s rbtree
  bitmaps do, not one bit per block, so it grows with what is in use rather
  than with the device ([#11](https://github.com/glennswest/mkfs.ext4.rs/issues/11)).
  `formatscale --check`: a forced check of the fresh filesystem adds 256 MiB
  to the peak at 256 TiB (85 s; the bitmap alone was 8 GiB) and 1.0 GiB at
  1 PiB (314 s; was 32 GiB), most of it the decoded descriptor table, which
  `e2fsck` holds too.
- **Inode counts that fit 32 bits.** From 256 TiB the size class's inode
  ratio asks for 2^32 inodes or more. As with `mke2fs`, the request is capped
  at 2^32 − 1 (with `64bit`; refused without it) and inodes per group come
  down until the total fits: 2032 per group at 256 TiB, 496 at 1 PiB
  ([#9](https://github.com/glennswest/mkfs.ext4.rs/issues/9)).
- **No device round trip.** The `BlockDevice` trait is the seam. A consumer
  formats its own in-memory or network-backed volume directly — no loopback,
  no `/dev` node, no shelling out to `mkfs.ext4`.

It is also *correct by reference*. The spec gives the shape; the differences a
comparison against real `mke2fs` output turns up are what give the values. Each
one is chased to a reason rather than adjusted until it disappears — which is
the difference between matching and merely resembling.

## Presentation

*Writing a Rust Library with AI* — how this crate came to exist, the three-day
analysis loop it broke out of, the method, and what each kind of verification
caught (36 slides):

- [PDF](docs/presentation/ext4-rust.pdf)
- [HTML deck](docs/presentation/ext4-rust.html) — open in a browser, arrow keys to navigate
- also in [glennswest/presentations](https://github.com/glennswest/presentations/blob/main/WritingARustLibraryWithAI.pdf)

## Status

The formatter works and is verified against a real kernel, in a throwaway VM
and with no root anywhere (#15). `tests/vm/build-image.sh` (run by `sc-build`)
makes a UEFI disk: the Shell starts the build box's kernel with a busybox
initramfs holding real `e2fsck` and our `mkfs-ext4` / `fsck-ext4`.
`stormcentral testhost boot` boots it in a fresh VM, watches the serial console
and destroys the VM. Its init (`tests/vm/init.sh`) formats twelve
configurations — ext2, ext3 and ext4, with and without a journal, 1 KiB and
4 KiB blocks, 4 KiB sectors, `mmp`, `meta_bg`, `orphan_file`, 128-byte inodes,
16 MiB to 64 GiB (lazy) — and runs each through:

    e2fsck -fn + fsck-ext4 -fn -> loop mount rw -> write, mkdir, 300 files
      (an htree), unlink, 4 MiB -> unmount -> e2fsck -fn + fsck-ext4 -fn
      -> remount ro, read back

It prints `VERIFY PASS` or `VERIFY FAIL <why>`:

    SC_BUILD_OUT=tmp/ext4-verify.img SC_BUILD_OUT_TO=tmp/ext4-verify.img \
      sc-build 'tests/vm/build-image.sh tmp/ext4-verify.img'
    stormcentral testhost boot nanatest1 --image tmp/ext4-verify.img \
      --expect 'VERIFY PASS' --fail 'VERIFY FAIL' --timeout 900 \
      --url http://stormcentral.g8.lo

Last run: `VERIFY PASS` on nanatest1 (run 660773170b), kernel 7.2.8, e2fsprogs
1.47.3. The first run found a checker bug: `fsck-ext4` misread an htree root
the kernel wrote (fixed in 69c45e4).
The older `tests/verify-on-linux.sh` runs the same stages over ssh against a
Linux host, but it loop-mounts there, so it needs root on that host. It is
kept for a machine of your own and is not run here.
`cargo test` runs the golden (geometry and structural compare),
sector-size, journal-floor and strict-sector suites in `tests/` and needs no
privilege. Where `debugfs` and `e2fsck` are installed it also runs
`tests/journal_e2fsprogs.rs`: journals and orphans set up by `debugfs`,
repaired by real `e2fsck -fy` and by this checker, and the images compared
block by block.

Geometry and feature masks are asserted against golden filesystems produced by
real `mke2fs` 1.47.3, which is byte-reproducible once the UUID, hash seed and
`SOURCE_DATE_EPOCH` are pinned.

See `CLAUDE.md` for the work plan and what is still outstanding.

## Consumers

Each pins a release tag or its commit (checked against their Cargo.toml / Cargo.lock, 2026-12-02;
stormblock-registry's lock is still on 4.1.1 and so carries the #25 and #33 bugs until it takes
fio-ext4 1.8.3):

- [`fio-ext4`](https://github.com/glennswest/fio.ext4.rs) — reads and writes
  files inside the filesystems this crate creates, in userspace. Commit e009cf4 (= `v4.1.3`, fio-ext4 v1.8.3 to v1.8.5),
  `features = ["std"]`.
- [`stormblock`](https://github.com/glennswest/stormblock): filesystem
  templates ("mkfs once, clone forever"), formatted in place through the
  `BlockDevice` seam. Commit e009cf4 (= `v4.1.3`), `features = ["std"]`: the streaming
  formatter (#10) and the run-length fsck map (#11).
- [`stormuefi`](https://github.com/glennswest/stormuefi): the UEFI loader.
  `v3.0.0` with `default-features = false` — the `no_std` core and the
  synchronous `read` path (`BlockReader`, `Ext4`), which therefore has to stay
  stable.
- [`stormblock-registry`](https://github.com/glennswest/stormblock-registry):
  image filesystems, through `fio-ext4`'s re-export rather than a direct
  dependency. Its `Cargo.lock` resolves `v4.1.1` (14d5af8).
- stormcos `tools/fs-scale`: format and fsck measured at PB sizes on a sparse
  in-memory device. `v4.1.0`, `features = ["std"]`.

## Licence

`MIT OR Apache-2.0`, at your option — the Rust ecosystem's usual pair. The MIT
arm is GPLv2-compatible, so this imposes nothing on a kernel or RHEL consumer.
