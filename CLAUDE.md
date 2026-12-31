# CLAUDE.md — mkfs-ext4

Async, parallel ext2/ext3/ext4 formatter and checker in pure Rust. Reimplements
`mke2fs` and `e2fsck` from the ext4 specification, held to real `mke2fs`
output by a comparison tool, with the e2fsprogs source consulted at the
specific points where the two differ.

- **Crate:** `mkfs-ext4` (lib `mkfs_ext4`)
- **MSRV:** 1.85 (clap 4.6), `rust-version` in `Cargo.toml`.
- **Version:** 5.1.1 — see `Cargo.toml` (single version location). Tag
  `v5.1.2` carries the #88 fix on v5.1.1, from branch `release/5.1`
  (2026-12-30; main itself still says 5.1.1). Tag
  `v5.1.1` carries the #43–#48 and #55 fixes (2026-11-29). Tag
  `v5.1.0` is the #41 / #42 review fixes (2026-11-21), `v5.0.0` the #40 MMP lease fix (2026-11-20), `v4.1.3` the #33 fix, `v4.1.2` the #25 fix (both 2026-11-07); `v4.1.1`
  is on 14d5af8 (#20).
- **License:** MIT OR Apache-2.0
- **Repo:** https://github.com/glennswest/mkfs.ext4.rs
- **Directory:** `~/src/mkfs.ext4.rs` (the stormcentral session checkout). The
  crate covers ext2/ext3/ext4 from one code path, exactly as `mke2fs` does.
- **Ships as:** a git dependency pinned to a release tag. It is not on
  crates.io and has no container or golden. Consumers (re-checked on GitHub
  2026-12-02, #36): stormblock (v24.47.0)
  and fio-ext4 (rev e009cf4 = `v4.1.3`, `features = ["std"]`; stormblock since
  v24.0.1, fio-ext4 since v1.8.3, now v1.8.5), stormuefi (`v3.0.0`, no_std `read` path), stormcos
  `tools/fs-scale` (`v4.1.0`, `std`), and
  stormblock-registry through fio-ext4's re-export (its lock still resolves
  `v4.1.1`). README lists them. The
  `cli` feature also builds the `mkfs-ext4` / `fsck-ext4` binaries.
- **Build/test:** `sc-build` (`cargo build && cargo test`). A release or
  issue build also runs clippy on both feature sets, exactly:
  `cargo clippy --all-targets -- -D warnings` (default features) and
  `cargo clippy --lib --no-default-features -- -D warnings` (the `no_std`
  core: lib only, since the tests and examples need `std`; `--all-targets`
  there fails with E0432, the false #26). The golden,
  sector-size, journal-floor and strict-sector suites in `tests/` need no
  privilege. The real-kernel check is `tests/vm/` through `stormcentral
  testhost boot` (see Verified). `tests/verify-on-linux.sh` loop-mounts, so it
  needs root on its target host. A session does not run it: see the root rule
  in `../CLAUDE.md`.

## Why this exists

`stormblock` has a formatter at `src/fs/ext4.rs` that produces filesystems the
Linux kernel mounts and writes, and that **RouterOS (lwext4) mounts but refuses
every write to** — stormblock#39. Three days went into adjusting that code
against the symptom. This crate does not extend it and does not start from it.

The rule here: **match what `mke2fs` actually writes, field for field.** Write
from the spec, diff the result against real `mke2fs` output, and for every
difference go to the source at that one point to find out why it is there. Where a value is a judgement call in our code and a
computed default in `mke2fs`, we compute it the way `mke2fs` does. A consumer
that disagrees with real `mke2fs` output is then a consumer bug with a reference
to point at, not an open-ended guess about feature flags.

## Design constraints

1. **Async, and parallel across devices.** `BlockDevice` takes `&self` for
   reads and writes, so one formatter run fans out across block groups and many
   formatter runs proceed concurrently. stormblock formats many volumes at once;
   the original was serial.
2. **Pure Rust, no C.** The engine consuming this is pure Rust by design.
3. **Device-agnostic.** The `BlockDevice` trait is the seam. stormblock plugs
   its thin volumes in directly — no file, no loopback, no round trip.
4. **Byte-exactness is testable.** Golden tests compare our output against
   recorded real `mke2fs` output for the same geometry.

## Work plan

- [x] Issue #88 (P0, owner 2026-12-30, ahead of #86): with `resize_inode`
      and no reserved descriptor blocks (under 16 MiB at 4 KiB) inode 7 was
      empty, and the kernel growing it past 8 GiB called it corrupted. Inode 7
      now gets its double indirect block whenever the feature is set. Released
      alone as v5.1.2 from branch `release/5.1` (v5.1.1 plus this), as main is
      6.0.0-breaking and unverified. Tests: `tests/resize_inode_e2fsprogs.rs`,
      `format::tests::a_filesystem_with_no_reserved_descriptors_*`, VM
      `grow_tiny` (1, 4, 16 MiB to 10 GiB online).
      **Done 2026-12-30.** sc-build on 60242b1: 236 lib tests, every suite,
      clippy `-D warnings` both feature sets. VM run 858d5f3e1b (kernel
      7.3.6, e2fsck 1.47.3): `VERIFY PASS`, all three grown online to 10 GiB,
      kernel log and `e2fsck -fn` clean. Tag `v5.1.2` is on 60242b1. The same
      fix is on main (71beb5e), not built there.

- [ ] Issue #86 (P1), with #68: `fsck -y` stamped a valid checksum onto a
      descriptor with impossible pointers, after which `e2fsck` no longer took
      the backup and lost every file. Plan, as `e2fsck`'s `main` does:
      1. `group_descs_error` = `ext2fs_check_desc` (every bitmap and inode
         table inside its group, or the filesystem under flex_bg, and on no
         block other metadata holds), asked before the journal is touched and
         again after a replay.
      2. #68: a backup open reads the descriptors after that backup (under
         meta_bg, each meta group's second copy), clears the UNINIT flags and
         `itable_unused`.
      3. On failure, `-y` and `-n` take superblock and descriptors from the
         first backup that is itself sound and describes the same filesystem;
         `-p` halts as before. With no such backup nothing is written.
      4. A primary superblock that does not open is taken from a backup too,
         and `-b BLOCK [-B SIZE]` names one.
      **State 2026-12-30:** code complete on main (3c596da), never built: its
      build was cancelled for #88. Next: one sc-build, one VM boot, close both.
      5. Tests: `fsck::tests` "#86", `tests/backup_e2fsprogs.rs` (the issue's
         recipe beside real `e2fsck`), a VM case with a mounted file.

- [x] Issue #58 (P1): repair a primary metadata checksum mismatch in `-y`
      after verifying a checksum-valid backup has matching filesystem geometry
      and identity. Refuse writes if no matching backup can be found.
      Keep `-n` read-only; cover both on a disposable block device with a
      mounted file read after repair. Build and run the kernel VM once for the
      complete change.
      **Done 2026-12-02** (ae0e40e, 4e6873e). sc-build on 0c3c634: 239 lib
      tests, every suite incl. `fsck_cli::a_corrupt_primary_checksum_*`,
      clippy both feature sets. VM run 3f0ee18586 (kernel 7.3.6): `-fn`
      read-only, `-fy` fixed, fsck clean, mounted file persisted.

- [x] Batch 2026-12-02, after #58. Each with sc-build on 0c3c634 (239 lib
      tests, every suite, clippy both feature sets) unless noted:
      #29 (baa9cae) the inode retry restores the block count, as
      `ext2fs_initialize`; counts pinned to `mke2fs -n` 64 MiB–1 GiB at 4 KiB
      sectors. #23 (f0a86ec, 0c3c634) `sparse_super2`: `s_backup_bgs` =
      [1, last] and every has-super rule follows it;
      `tests/sparse_super2_e2fsprogs.rs` equals `mke2fs -O sparse_super2`
      placement 1 MiB–8 GiB, `e2fsck -fn` clean. #32 (46b3dba) fsck reads
      every orphan file block, `-y` rewrites a bad one; VM run be63e12b4e:
      the kernel refused the corrupt block, repaired, mounted, read back. #37
      (c6f63aa) classic copies hold `min(first_meta_bg, desc_blocks)` under
      meta_bg; `meta_bg_e2fsprogs` first_meta_bg 3 case. #35 (d95fd9c)
      `mke2fs -d` 1.47.3 does not share xattr blocks, so the VM makes the
      kernel share one on four inodes (run e72df4525e, both checkers clean).
      #18 (231be69, a119970) `-y`/`-p` repair a descriptor checksum as
      e2fsck does, and the preen halt goes to stderr as e2fsck prints it;
      `fsck_cli::the_command_line_matches_real_e2fsck` pins the differences
      left. #21 part 1 (a882486) `-O fast_commit` journal laid out as
      `mke2fs` (`tests/fast_commit_e2fsprogs.rs`); replay is still open.
      #62 (4f15755, aa79df2, 7981d7b), found by that test: a one-member last
      flex group keeps `mke2fs`'s `table_offset` gap, the resize DIND comes
      from `mke2fs`'s goal, and `s_overhead_clusters` is written (it was 0;
      `compare` calls it incidental), equal to all seven goldens. sc-build on
      7981d7b: 240 lib tests, every suite, clippy both feature sets. #30
      (`formatscale`, zeroed_medium + lazy): 1 TiB writes 18,579,456 bytes
      (#22's baseline), 7,032,832 with `meta_bg,^resize_inode` (2.6×), both
      fsck clean; 1 PiB writes 4,834,263,040 either way, since past ~192 TiB
      the layout is meta_bg already. Final VM run ee066b9b3a (7981d7b). #30 (c76d848) `formatscale --features`, bytes written. #36 / #27
      docs (pins re-checked on GitHub; exact clippy commands above).

- [x] Issues #56 and #57 (P2): remove unverified e2fsprogs 1.47.4 behavior
      claims from the 2026-10-13 and 2026-11-07 research notes. Keep the
      upstream release-note link and #28's test-reference follow-up; neither
      note records a 1.47.4 differential or VM run.

- [x] Issue #55 (P1): make the Linux CLI hold an exclusive block-device open
      through formatting and repairing checks, refuse a mounted or busy target
      before any write, and verify mounted/unmounted loop paths plus inaccessible
      targets in the disposable kernel VM. `cf956c1` passed sc-build job
      `f3e04277e6` (235 library tests and all other suites, all-target check)
      and image boot `00ba926a9b` on nanatest1: mounted loop target refused
      unchanged in every writing mode, unmounted mkfs and fsck accepted,
      missing target refused, and all twelve existing kernel cases passed.

- [x] Work the specification, with the e2fsprogs source (`ext2_fs.h`,
      `mke2fs.c`, `initialize.c`, `alloc_tables.c`, `csum.c`, `mkjournal.c`,
      `mke2fs.conf.in`) as the place to look up why a specific difference
      exists
- [x] Scaffold the crate
- [x] `device` — async `BlockDevice` trait, file / memory implementations
- [x] `structs` — superblock, group descriptors, inode, dirent, extents
- [x] `csum` — crc32c metadata_csum, crc16 legacy GDT, checksum seed
- [x] `layout` — mke2fs geometry: block/inode sizing, groups, flex_bg,
      sparse_super backups, reserved GDT blocks
- [x] `format` — parallel async formatter
- [x] `journal` — ext3/ext4 journal creation (JBD2 superblock, mke2fs sizing)
- [x] `params` — mke2fs profiles, size-class defaults, `-O` feature parsing
- [x] Golden references captured from real mke2fs; geometry and features
      asserted against all six
- [x] `tests/verify-on-linux.sh` — e2fsck, mount, write, unmount, e2fsck on a
      real kernel. All eight configurations pass.
- [x] `compare` — structural diff between two filesystems; zero structural
      difference from real mke2fs across all six golden references
- [x] `fsck` — check passes plus repair
- [x] CLI binaries `mkfs-ext4`, `fsck-ext4`
- [x] `../fio.ext4.rs` — async userspace read/write into the image, no kernel
- [x] `mmp` — multiple mount protection (`EXT4_FEATURE_INCOMPAT_MMP`, 0x100).
      Format-time: allocate `s_mmp_block`, write `mmp_struct` with
      `EXT4_MMP_SEQ_CLEAN`, honour `-O mmp` and `-E mmp_update_interval`.
      Open-time: the race-and-wait protocol — stamp a sequence, sleep
      `2 × mmp_check_interval`, re-read, refuse if it moved; then heartbeat
      while the device is held. This is the fence that stops two hosts from
      mounting one stormblock volume read-write and destroying it, and
      `mmp_nodename` makes the refusal name the holder instead of guessing.
- [x] `meta_bg` (past ~200 TiB) and `orphan_file` (last feature gap)
- [x] `dir_index` — the directory hash and htree format here, maintained in
      `fio-ext4`. Hash values asserted against `debugfs -R "dx_hash"`; trees
      checked by real `e2fsck` and walked by a real kernel.
- [x] `read` — synchronous `no_std` read path, so firmware can link the reader
      instead of a second implementation of the format drifting against this one
      (issue #2). `structs` was already sync; only `fs` and `device` were async.
      `BlockReader::read_at` fails with `ReadError`, the device's status word
      carried through to `Error::DeviceRead` (3.0.0).
- [x] `cache` — write-back block cache over `BlockDevice` (issue #4). sbregistry
      measured ~280x–1065x write amplification unpacking layers through
      fio-ext4 over NVMe/TCP: every few KiB of payload re-reads and re-writes
      the same bitmap, inode-table, extent-node, group-descriptor and
      superblock blocks, with the device as the only metadata cache. The fix at
      this seam: `CachedDevice<D>` wraps any `BlockDevice` with a bounded
      write-back LRU at block granularity — reads served from cache, writes
      absorbed as dirty blocks, batch eviction and `flush()` write back
      contiguous runs coalesced. Lazy durability between sync points is the
      consumer's stated contract (discard-and-rebuild on a torn build, `flush()`
      before seal). The O(1) tail-append allocation scan is fio-ext4's half —
      filed there, not fixed here.
- [x] Issue #5 (fio.ext4.rs#4 is the read side): a device that enforces its
      4096-byte logical block refuses the sub-block I/O this crate issues at
      aligned offsets — the 1024-byte superblock, individual inodes, the group
      descriptor table at its exact byte length. A loop device hid it with a
      kernel read-modify-write. Not fixed with a wrapper that does the same:
      `Geometry` already guarantees a block is never smaller than a sector and
      is whole sectors, so **every device operation is a whole filesystem
      block at a block boundary** and alignment follows. The formatter owns
      every block it writes and assembles full ones (block 0 is boot area plus
      superblock in one write, the descriptor table is padded to blocks as
      `mke2fs` writes it, reserved inodes go out grouped by inode-table
      block); `Filesystem` reads and writes the block an inode or the
      superblock lives in, the unit the kernel's buffer heads use. `open`
      alone consults the sector size, before the block size is known.
      `MemDevice::strict` is the test device that refuses unaligned I/O.
- [x] stormblock integration path: stormblock formats its templates through
      the `BlockDevice` seam (then `v3.0.0`; now rev e009cf4 = `v4.1.3`). stormblock#39 is closed.
- [x] Issue #6 — **decided (owner, on #6): match `e2fsck`.** A clean
      filesystem is skipped unless `-f` / `FsckOptions::force`. Pass 0 runs first, then `e2fsck`'s `check_if_skip` reasons in its order
      (errors or pass-0 findings, not cleanly unmounted, backup superblock
      differs when repairing, mount count, last-check time in the future,
      check interval). Two added reasons in the safe direction: journal needs
      recovery, orphans pending (this checker replays and releases neither).
      A skip reports `clean, N/M files, A/B blocks` from the superblock, and when
      repairing it first updates the superblock's free counts from the
      descriptors. A full check that repairs sets `s_state`, `s_lastcheck` and
      `s_mnt_count` the way `e2fsck` does, or a filesystem due by mount count
      would stay due for ever. `FsckReport::scope` says which happened.
      `FsckReport` gains a field, so this is 4.0.0.
      **State 2026-09-27 (session restart):** code 53019ac, docs 5e6312f, both
      pushed. `sc-build` on 53019ac exited 0 (integration suites seen
      passing; the lib unit-test summary was cut off by `tail`). The
      `sc-build 'cargo test --lib fsck::'` re-run never started: dev.g8.lo
      dropped the connection, then refused SSH (2026-09-27, doc refresh
      527a10d). The `fsck::tests` (19) passed by name on bca2817 (#10's
      sc-build). **Released** in v4.0.0 (#14).
- [x] Issue #7 (P2): check and repair run without journal replay or orphan
      release. **Done, released in v4.1.0.** Option 1 of the issue (the owner's #6 rule:
      match `e2fsck`). Plan, in `e2fsck`'s order (`unix.c`, `journal.c`,
      `super.c`):
      1. `recovery` module: load the internal journal (inode 8), validate
         the JBD2 superblock, and replay as `jbd2_journal_recover` does —
         PASS_SCAN / PASS_REVOKE / PASS_REPLAY, descriptor tags in all four
         layouts (32/64-bit, csum v2, csum v3), escaped blocks, revoke
         records, wrap-around, commit/descriptor/data checksums. Then
         `s_start = 0`, `s_sequence = end + 1`, `s_errno` carried into
         `ERROR_FS`, the filesystem reloaded and `needs_recovery` cleared.
         Read-only (`-n`): skipped with `e2fsck`'s warning. Journal data with
         the flag clear: `PR_0_JOURNAL_RUN` (fixed with `-y`, halts `-p`).
         A journal this code cannot replay (external, fast_commit, unknown
         features, corrupt superblock): Serious, and nothing is written.
      2. Orphan release after pass 0, writing modes only (`release_orphan_
         inodes`): the `s_last_orphan` chain and `orphan_file` entries;
         links 0 → free blocks, xattr block ref, inode; links > 0 → truncate
         to `i_size` (extent trees and indirect maps). Bitmaps, descriptors
         and superblock counts updated as `ext2fs_*_alloc_stats2` does.
      3. Both are reported as notes (`e2fsck`'s messages, which it does not
         count as fixes: exit 0 alone), not as repairs. Non-breaking: 4.1.0.
      4. Tests: synthetic journals in every tag layout; and, where `debugfs`
         and `e2fsck` are on the host, a differential test — journal written
         by `debugfs jo/jw/jc`, replayed by real `e2fsck` and by us, images
         compared.
      **State 2026-10-06:** all four done (`src/recovery.rs`,
      `src/orphan.rs`, fsck wiring, `tests/journal_e2fsprogs.rs`). sc-build on
      89edf35: all five journal differential cases byte-identical to real
      `e2fsck -fy`; the orphan case differed only in backup descriptor
      blocks (e2fsck writes the primary only, `MASTER_SB_ONLY`) — fixed in
      783da0b with `Filesystem::flush_primary_group_descs`, plus two
      test-helper bugs. sc-build on 3bdfd42: 195 lib tests, every suite,
      the 6 differential cases, clippy `-D warnings` on both feature sets.
- [x] Issue #10 (P1): `format()` RSS grows ~8 KiB per group (18 GiB at
      256 TiB, 1 PiB > 32 GiB). Cause: `write_filesystem` builds every
      group's `GroupState` (a block-sized block bitmap and inode bitmap each)
      and the whole descriptor table before writing. Plan: stream it. Walk the
      descriptor table in bounded chunks of descriptor blocks, and build,
      write and drop each group's bitmaps inside the chunk, keeping only its
      encoded descriptor. Write each finished chunk to every descriptor copy
      (group 0 and the classic backups at `loc + chunk`, and each meta_bg
      block's own three groups). Memory is then bounded by concurrency × 2
      blocks plus one chunk. Byte-for-byte identical output: asserted by a
      test that formats with a 1-block chunk and with the default, plus the
      golden suites. fsck's share of the issue (same peak at 256 TiB) is
      filed on its own if it has the same cause.
      **Done** (bca2817, measured on 5754365): sc-build passed every suite and
      clippy `-D warnings`. `examples/formatscale.rs`, RSS less stored
      metadata: 20 MiB at 256 TiB, 71 MiB at 1 PiB. fsck's cause is
      different (a flat one-bit-per-block map), filed as #11 (P2). Next
      release: this is a perf fix plus a `Params::concurrency` fix, and it
      rides in 4.0.0 with #6.
- [x] Issue #9 (P1): the default inode count wraps at 256 TiB —
      `(bytes / ratio) as u32` is exactly 2^32, so 0, and the layout gets 8
      inodes per group. Fix as `mke2fs` does: past 2^32 − 1 requested inodes,
      cap at 2^32 − 1 with `64bit` and refuse without it ("raise inode
      ratio?"); then `initialize.c`'s `ipg_retry` — while `ipg × groups`
      overflows 32 bits, `ipg − 1` and round again. fsck's "not clean" is the
      formatter: inodes 1–11 (12 with orphan_file) are written to group 0, and
      at 8 per group inodes 9–11 belong to group 1 (group 0's free-inode count
      underflows). `Geometry::compute` refuses a layout whose group 0 cannot
      hold the reserved inodes. Tests at 256 TiB and 1 PiB.
      **Done** (77609b8, 16895a2, tests pinned to mke2fs in the next commit):
      inode counts equal real `mke2fs -n` 1.47.3 at 256, 300 and 1024 TiB;
      `formatscale 256 --check` formats and force-checks clean (0 problems).
      Rides in 4.0.0 with #6 and #10.
- [x] Issue #8 (P2): `fsck-ext4` takes only `-n -y -f -v`. `e2fsck`'s `-p`/`-a`,
      `-C` and the rest are clap usage errors that exit 2 ("corrected,
      reboot") instead of working or exiting 16. Against the owner's #6 rule
      that e2fsck scripts must work unchanged. Plan:
      clap errors exit 16 (`--help`/`-V` 0); `-p`/`-a` = new
      `FsckOptions::preen`: repair only what `e2fsck` flags `PR_PREEN_OK`
      (the link-count, bitmap and free-count repairs this checker makes),
      and on anything else write nothing, set `ERROR_FS` as `preenhalt`
      does and exit 4 with "UNEXPECTED INCONSISTENCY; RUN fsck MANUALLY";
      pass 4 decides before it writes so a halt leaves no partial repair.
      `-p`/`-a`/`-n`/`-y` conflicts exit 8 with e2fsck's message (owner,
      on #8). `-C fd` accepted and ignored, `-t` prints elapsed time.
      `-b -B -c -D -E -j -k -l -L -z` refused with exit 16. README lists both.
      **Done** (5790681): sc-build passed every suite and clippy
      `-D warnings`; `tests/fsck_cli.rs` runs the binary for each exit code,
      `fsck::tests::preening_*` cover the library. Rides in 4.0.0 with #6,
      #9 and #10 (`FsckOptions` gains `preen`, `FsckReport` `preen_halted`).
- [x] Issue #14 (P2): release #10's streaming format as a tag — consumers
      pinned to `v3.0.0` still held ~18 GiB at 256 TiB. `chore(release):
      v4.0.0` (with #6, #8, #9, #10), tagged after sc-build passed on the
      release commit (all suites, clippy `-D warnings`, `formatscale 256
      --check`: 20.6 MiB over stored, 0 problems). Tag pushed, #14 and #6
      closed; stormblock#300 / #289 told to move their pin.
- [x] Issue #11 (P2): fsck's pass-1 block map is a flat bitmap, one bit per
      block — 8 GiB at 256 TiB, 32 GiB at 1 PiB. `e2fsck` has used rbtree
      (extent) bitmaps by default since 1.42. Plan: replace
      `Bitmap` with `BlockRuns`, a `BTreeMap<u64, u64>` of start → end that
      merges on insert and reports the overlap (duplicate detection); pass 0
      claims inode tables and superblock/descriptor areas as ranges; pass 5
      builds each group's expected bitmap from a range query. Measure at
      256 TiB with `formatscale 256 --check` (now prints the peak after the
      check). Output unchanged: the existing fsck tests and goldens.
      **State 2026-10-06:** code 20e97d2 + 7c1e109 (`contains` test-only),
      pushed. sc-build on 20e97d2: 197 lib tests and every suite pass;
      on 7c1e109: clippy `-D warnings` on both feature sets, `fsck::` 24
      tests. Remaining: the `formatscale 256 --check` / `1024 --check`
      measurement — two sc-build attempts got no slot in an hour (exit 75).
      Then README's #11 line gets the numbers and #11 is closed.
      **Done 2026-10-07** (sc-build on 2386a84): `formatscale 256 --check`
      0 problems, fsck 85 s, +255.8 MiB peak over the format (was 8 GiB of
      bitmap); `1024 --check` 0 problems, 314 s, +1023.7 MiB (was 32 GiB).
      What remains is mostly `Vec<GroupDesc>` (8.4 M groups at 1 PiB).

- [x] Issue #15 (P2): kernel verification in a throwaway VM through
      `stormcentral testhost boot` (owner, 2026-10-06), not root anywhere.
      Plan, after mkfs.xfs.rs#11's recipe (passed on
      nanatest1): `tests/vm/build-image.sh OUT` (run by sc-build, out via
      `SC_BUILD_OUT`) makes a GPT disk — ESP with the UEFI Shell, whose
      `startup.nsh` starts dev's kernel with a busybox initramfs holding the
      ext4/loop modules, e2fsprogs' `e2fsck` and our `mkfs-ext4` /
      `fsck-ext4`. `tests/vm/init.sh` (PID 1) formats each case (ext2, ext3,
      ext4 ± journal, 1 KiB blocks, 4 KiB sectors, mmp, meta_bg,
      orphan_file, a large lazy one), `e2fsck -fn` and `fsck-ext4 -fn`,
      loop-mounts rw, writes, unmounts, both checkers again, remounts and
      reads back; prints `VERIFY PASS` / `VERIFY FAIL <why>`. Then
      `testhost boot nanatest1 --image tmp/ext4-verify.img --expect
      'VERIFY PASS' --fail 'VERIFY FAIL'` (the boot machine must list
      `mkfs.ext4.rs`; ask the master if refused).
      **State 2026-10-07:** `tests/vm/` pushed (3050484). The image build
      (`SC_BUILD_OUT=tmp/ext4-verify.img SC_BUILD_OUT_TO=tmp/ext4-verify.img
      sc-build 'tests/vm/build-image.sh tmp/ext4-verify.img'`) has not run
      yet: no build slot in an hour (exit 75, stormcentral#477). Next: build
      it, boot it, fix what the kernel finds, docs, close #15.
      **Done 2026-10-07.** First boot (run d8b822d263): `fsck-ext4` called
      the kernel's htree root a bad checksum (e2fsck clean). Fixed in
      69c45e4: tail found by the rec_len chain, dx_tail checked. Second boot
      (660773170b): `VERIFY PASS`, all twelve cases.

- [x] Issue #20 (P1): `v4.1.1` was never tagged. Plan, as #14 did for
      v4.0.0: sc-build on the release commit 14d5af8 itself (a worktree at
      that commit under `tmp/`) — build, tests, clippy `-D warnings` on both
      feature sets, `formatscale 256 --check`; then tag `v4.1.1` on 14d5af8,
      push the tag, check `cargo` resolves it, tell the pinned consumers.
      **Done 2026-10-13.** sc-build on 14d5af8: build, 198 lib tests and
      every suite, clippy `-D warnings` (default; and `--no-default-features`
      on the lib — `--all-targets` there builds std-only tests, which filed
      the false #26), `formatscale 256 --check` 0 problems, fsck +255.6 MiB.
      Tag pushed; `ls-remote` resolves it to 14d5af8. Consumers told:
      stormblock#300 / #289, fio.ext4.rs#15, stormcos#552. stormuefi pins
      v3.0.0 for the no_std `read` path, which v4.1.1 does not touch.

- [x] Issue #25 (P3): pass 1 does not count an inode's xattr block
      (`i_file_acl`): false `i-blocks-wrong` per inode with spilled xattrs,
      and the blocks reported free in pass 5 (e2fsck clean; stormblock#86,
      stormblock#293). Plan, as `e2fsck`'s `check_ext_attr`: a non-zero
      `file_acl` counts one block toward `i_blocks` for every inode that
      points at it; the block is claimed once (shared blocks, `h_refcount`
      > 1, as `mkfs.ext4 -d` writes them, are not `block-owned-twice`); on
      the first reference check magic, `h_blocks == 1` and the metadata_csum
      checksum; after pass 1, references seen vs `h_refcount`
      (`PR_1_EXTATTR_REFCOUNT`). Tests: a shared block on two inodes checks
      clean; bad magic, wrong refcount, missing count are found; and a
      debugfs `ea_set` differential case (e2fsck -fn and ours both clean).
      **Done 2026-11-07** (2da8d4e). sc-build: 202 lib tests (the four new
      `fsck::tests::*xattr*`), every suite, clippy `-D warnings` on both
      feature sets; `tests/xattr_e2fsprogs.rs` ran against e2fsprogs 1.47.3
      (ext4 1k/4k ± journal, ext2: e2fsck -fn rc 0, ours clean). Released
      as v4.1.2 for fio-ext4 / stormblock#293 to pin.

- [x] Issue #33 (P1): `Filesystem::write_group_descs` ignores meta_bg —
      it writes the whole table at `first + 1` of every superblock group, so
      under meta_bg (automatic past ~192 TiB at 4 KiB blocks, or `-O
      meta_bg` over one descriptor block) the first flush overwrites bitmaps
      and inode tables (stormblock#512). Plan, as `ext2fs_flush2` /
      `ext2fs_super_and_bgd_loc2`: the classic part (all blocks without
      meta_bg; the first `min(first_meta_bg, desc_blocks)` with it) to every
      superblock group whose meta group is below `first_meta_bg` (group 0
      only when `primary_only`); each meta group's block, encoded one at a
      time rather than a whole-table buffer, to its first, second and last
      group after that group's superblock copy (all three even when
      `primary_only`, as ext2fs does). `read_group_descs` honours
      `first_meta_bg` the same way (`ext2fs_descriptor_block_loc2`). Tests:
      a flush straight after a format changes no byte of the device
      (classic, meta_bg, meta_bg with first_meta_bg 1, primary-only); a
      changed descriptor reaches all three copies; fsck clean; and an
      e2fsprogs case (meta_bg image flushed, `e2fsck -fn` rc 0).
      **Done 2026-11-07** (9f2ac69, 3b185f6). sc-build on 3b185f6: 0
      warnings, 204 lib tests, every suite, clippy `-D warnings` on both
      feature sets; `meta_bg_e2fsprogs` (16/64 GiB meta_bg, 64 GiB classic)
      e2fsck -fn rc 0. Released as v4.1.3 for fio-ext4 / stormblock#512.

- [x] Issue #40 (P0): two critical review findings (crossreview of 1e0dadd).
      `7546ce404b6c` (src/mmp.rs): `MmpLease::heartbeat` / `release` wrote
      without reading, so a host that paused past another's takeover would
      overwrite the new holder's claim or mark its live filesystem clean; and
      heartbeats reused the claim's sequence, which `acquire` reads as a dead
      holder. Plan, as the kernel's `kmmpd` and `ext2fs_mmp_update2` /
      `ext2fs_mmp_stop`: the lease keeps the block it last wrote; heartbeat
      and release read first and, if the block is not that, write nothing
      and answer `MmpRefusal::Lost` (stop writing); heartbeat advances the
      sequence (wrapping past `SEQ_MAX` to 1), a checker's stays `SEQ_FSCK`.
      `heartbeat` takes `&mut self` and both return the refusal: breaking,
      5.0.0 (no consumer calls the MMP API; checked in their checkouts).
      `e714fcdaac12` (src/fs.rs:482): already fixed by #33 (9f2ac69, v4.1.3)
      after the reviewed commit; the finding's requested test (an fsck repair
      on a meta_bg image over several descriptor blocks keeps the adjacent
      metadata and restores every primary) is added.
      **Done 2026-11-20** (c01d8ab). sc-build on c01d8ab: 0 warnings, 210
      lib tests (the new `mmp::tests::*` incl. pause/takeover/resume through
      the public lease, and `fs::tests::a_repair_under_meta_bg_*`), every
      suite, clippy `-D warnings` on both feature sets. Released as v5.0.0.

- [x] Issue #41 (P1): four review findings in `src/fs.rs` (crossreview of
      1e0dadd). Plan:
      `24146537d73e` unwritten extents: new `Filesystem::map_block` returns
      the physical block and whether its extent is unwritten;
      `resolve_block` keeps answering the physical allocation (writers and
      fsck need it); `read_file` and `read_dir` read an unwritten block as
      zeroes / no entries, as the sync `read` path already does. Additive:
      5.1.0. fio-ext4's `stream_file` has the same bug: filed there.
      `2fc889627985` `resolve_extent`: entries checked against `eh_max` and
      the node's capacity, root depth at most 5 (`EXT4_MAX_EXTENT_DEPTH`),
      each child exactly one level below its parent (so a self-pointing
      index is refused, not looped on). Corruption error, never a panic.
      `365c10e717d1` `lookup` of `.` / `..` in an indexed directory reads
      them from block 0 (the htree root holds them), linear fallback.
      `4af102b848bc` `Superblock::check_geometry` (no_std), as
      `ext2fs_open2`: block-size shift ≤ 6, cluster shift ≤ 19,
      `first_data_block < blocks_count`, 8 ≤ blocks per group ≤ 8 × block
      size, 1 ≤ inodes per group ≤ 8 × block size, inode size a power of
      two in 128..=block size, 64bit descriptor size a power of two in
      64..=1024, group count fits 32 bits; the descriptor table must fit
      the device. Called by `open`, `open_with_backup`, `reload` and
      `read::Ext4::open`; fsck stops after pass 0 on `zero-geometry` /
      `bad-inode-size`. Tests for each.
      **State 2026-11-20 17:25:** code 38ed3ef pushed (tests in
      `fs::tests::*` under "#41"; fio.ext4.rs#27 filed for its
      `stream_file`). Not yet built: the first sc-build got no slot in an
      hour (exit 75), the second has waited 4 h behind ~88 builds. Next:
      sc-build (build, tests, clippy `-D warnings` both feature sets), fix
      what it finds, `chore(release): v5.1.0`, close #41.
      **Done 2026-11-21.** The first build to run (16ed4d6, with #42) found
      two #41 gaps, filed by sc-build as #49 and #50: the sync
      `read::Ext4::open` did not refuse a descriptor table past the device
      (f87e6a9: it reads the table's last block), and the geometry check
      refused the bare superblock stormblock stamps (4225120: no blocks
      claimed, first data block 0, opens with no groups as before). sc-build
      on 4225120: 0 warnings, 222 lib tests, every suite, clippy `-D
      warnings` on both feature sets. Released as v5.1.0.

- [x] Issue #42 (P1): three review findings in `src/fsck.rs`.
      `2f81571e62c4` pass 3: `children` from ordinary entries naming a
      directory (never `.`/`..`), `..` kept as a claim and compared against
      them; disconnected directories' link counts not touched.
      `f771adccb6ac` `ScanState::blocks_complete` / `inodes_complete` (false
      on `unwalkable-block-map`, or on inodes skipped by `itable_unused` of a
      descriptor that failed its checksum) gate pass 5's block / inode
      repairs; `names_complete` (pass 2 read every dir block) gates link
      fixes. `5319d3d2a7d9` repair sets `h_refcount` to the references seen
      and restamps the checksum (only on a block whose checksum verified).
      Tests `fsck::tests::*` under "#42" (16ed4d6).
      **Done 2026-11-21.** sc-build on 4225120: the five #42 tests
      (`a_directory_with_no_name_is_disconnected_and_its_links_kept`,
      `a_dotdot_naming_the_wrong_parent_is_found`,
      `a_failed_map_walk_frees_nothing_in_repair`,
      `an_untrusted_descriptor_leaves_the_bitmaps_alone`,
      `a_wrong_xattr_refcount_is_repaired`) and every other suite pass,
      clippy `-D warnings` on both feature sets. Released as v5.1.0.

- [x] Issue #43 (major): `CachedDevice::write_back` cleared or removed a
      run's dirty blocks before awaiting the device write (finding
      `4023fa887fa7`), so a failed or cancelled flush/eviction lost
      acknowledged writes. Fix: assemble the run without touching the cache,
      clear or remove its blocks only after `write_at` returns Ok; eviction
      counts what actually left. `write_zeroes` calls the device before it
      drops cached copies. Tests `cache::tests::a_failed_*` /
      `a_cancelled_*` over a fault-injecting device (fail N after M writes,
      hang one write cut off by a timeout).
      **Done 2026-11-21** (e2ae0d5). sc-build on e2ae0d5: 227 lib tests
      (the five new cache tests among the 13 `cache::`), every suite, clippy
      `-D warnings` on both feature sets. Unreleased (CHANGELOG).

- [x] Issue #44 (major): the sync `read::Ext4::read_group_desc` assumed a
      contiguous table (`6224225bbf29`, `efc124177580`), wrong under meta_bg
      past the first meta block group. Fix, as `ext2fs_descriptor_block_loc2`:
      `Superblock::descriptor_block_loc` (no_std), used by `read.rs` and by
      `Filesystem::read_group_descs`; `group_has_super` moves onto
      `Superblock` too. `open` reads the last classic and the last
      distributed descriptor block. Tests `read::tests::an_inode_past_the_
      first_meta_group_*` (classic, meta_bg, first_meta_bg 1: every
      descriptor equals `Filesystem`'s, an inode in group 2·dpb+3 reads back)
      and `a_truncated_meta_bg_table_is_refused_at_open`.
      **Done 2026-11-21** (dc619d8). sc-build on dc619d8: 0 warnings, 229
      lib tests (both new `read::tests`), every suite, clippy `-D warnings`
      on both feature sets. Unreleased (CHANGELOG).

- [x] Issue #45 (major): lazy itable init skipped every table but group 0's
      even with no descriptor checksum to vouch for `itable_unused`
      (`98c0cd3f8e21`): stale inodes on reused storage looked live. Fix, as
      `mke2fs` `write_inode_tables`: under lazy, zero
      `ceil((ipg − itable_unused) × inode_size / block_size)` blocks — the
      whole table without csum (itable_unused is 0 there), only the used
      prefix with it. Test `format::tests::lazy_itable_init_zeroes_tables_
      no_checksum_vouches_for` on a 0xa5-filled device: ext2, ext3, ext4
      ^metadata_csum,^uninit_bg zeroed; ext4 and ext4 uninit_bg left alone;
      all fsck clean.
      **Done 2026-11-21** (62a7af4). sc-build on 62a7af4: 0 warnings, 230
      lib tests (the new one among them), every suite incl. the goldens,
      clippy `-D warnings` on both feature sets. Unreleased (CHANGELOG).

- [x] Issue #46 (major): `mkfs-ext4 DEVICE BLOCKS` ignored `BLOCKS` outside
      `-n` (`9bfee0c81803`): `format()` plans from `dev.size()` and was given
      the whole `FileDevice`. Fix: one byte size for preview and format, read
      as `mke2fs`'s `parse_num_blocks2` (blocks of `-b`, 1 KiB without it, or
      a `s/K/M/G/T` suffix), refused past the device; the format runs over
      the new `device::Prefix` view, which bounds every I/O to that size.
      Tests: `device::tests::a_prefix_formats_only_its_own_bytes` and
      `tests/mkfs_cli.rs` (0xa5-filled image: filesystem size from the
      superblock, every byte after it untouched, `fsck-ext4 -fn` clean,
      preview equals format, oversize/zero/garbage refused with nothing
      written).
      **Done 2026-11-21** (7a2b962; test fixes aabbacd, 5e4c17b, 6275e05 for
      the build failures sc-build filed as #51–#53). sc-build on 6275e05: 0
      warnings, 231 lib tests, every suite incl. the 3 `mkfs_cli` tests,
      clippy `-D warnings` on both feature sets. Unreleased (CHANGELOG).

- [x] Issue #47 (major): explicit `-g` not bounded by the bitmap, `-g 0` /
      `-i 0` divide by zero (finding `b149e6d4977b`). Fix, as `mke2fs`
      1.47.3 (each bound run with `mke2fs -n`): `-g` a multiple of 8 in
      256..=8 × block size, then capped at 65528; `-g 0` is the default
      (`mke2fs`, `ext2fs_initialize` `set_field`); `-i` in 1024..=64 Mi.
      Checked in `Geometry::compute`, before the first write. Tests
      `layout::tests::blocks_per_group_*`, `inode_ratio_is_bounded_*`.
      **Done 2026-11-21** (c4bea46, test fix 00c6398). sc-build on 00c6398:
      234 lib tests (the three new ones), every suite, clippy `-D warnings`
      on both feature sets. Found on the way, not changed: at 64 MiB `mke2fs
      -i 64Mi` makes 8 inodes per group (e2fsck clean, lost+found in group
      1), which `Geometry::compute` refuses by its #9 group-0 rule. The tree
      is not `cargo fmt` clean (not a gate; #54). Unreleased (CHANGELOG).

- [x] Issue #48 (minor): the sync `read::Ext4::read_dir` bounded `name_len`
      by the directory, not the entry's `rec_len` (finding `e829f511800a`).
      Fix: walk each block with `dirent::parse_block` (the `Filesystem`
      parser: rec_len inside the block, name inside rec_len), a malformed
      entry `Error::Corrupt`. Test `read::tests::a_name_past_its_record_is_
      corruption` (root's `..` name_len into `lost+found`'s record: both
      readers refuse).
      **Done 2026-11-21** (6d471dc). sc-build on 6d471dc: 0 warnings, 235
      lib tests (the new one among the 8 `read::tests`), every suite, clippy
      `-D warnings` on both feature sets. Unreleased (CHANGELOG).

- [x] Issue #63 (P1): batch 1 under the new workflow (owner, 2026-12-02):
      every open issue to production code, a full audit against e2fsprogs,
      then one build. Code a671ba3..HEAD, no build during the batch:
      #64 (0590e31) reserved blocks from the device's count; #12 bigalloc
      (0590e31, 342a6f3, a3f0856, 1f66283, 98fb358; 1 KiB-block bigalloc
      refused); #65 (a3f0856, e97be8c, bc3454a) journal extents as
      `ext2fs_fallocate`; #21 part 2 (c41a010) fast-commit replay; #28
      (fb7769a) `Params::e2fsprogs`, 1.47.4 default, `tests/e2fsprogs/
      build.sh` pins it for the differential tests; #22 closed by the owner
      (option 1, keep the default layout). Audit (five passes: CLI/API,
      fsck, fs/read, formatter, journal/orphan/MMP): fixed in 7e94c38,
      aaf0bbb, eb9b03f, 8ae44d4, a957955, 7669ade, 2e76613; the rest filed
      as #66–#81. Breaking: 6.0.0 (CHANGELOG). Owner, 12-02: RouterOS and
      lwext4 are out of every analysis; compatibility is Linux's
      mke2fs/e2fsck/kernel and stormkernel's ext4. Review on Fable next;
      its findings start batch 2.
      **Done 2026-12-02.** The build found four things, one commit each
      (#82 a test's -J size=1 at 1 KiB blocks, 77cc044; #83 two tests
      assuming pre-#65 journal extents, 014b888; #84 the #12 cluster check
      refused stormblock's bare superblock, 46c8800; #85 clippy, 53d0e1a).
      sc-build on 53d0e1a: 269 lib tests, every suite, doc tests, clippy
      `-D warnings` both feature sets; the differential suites against the
      host's e2fsprogs 1.47.3 and again against a pinned 1.47.4
      (`tests/e2fsprogs/build.sh`, `-V` checked, no skips); `formatscale
      256 --check` 0 problems (fsck 88.5 s, +255.9 MiB), `1024
      --cluster-size 65536 --check` 0 problems, `1024 --cluster-size
      262144` formatted. VM run f582e7b8b4 (kernel 7.3.6, e2fsck 1.47.4):
      `VERIFY PASS`, fourteen configurations incl. two bigalloc, and the
      guard, checksum, orphan, xattr and kernel fast-commit replay cases.

Open (2026-12-02): #66–#81 (audit findings, batch 2), and the Fable
review's findings when they come.
Unreleased since v5.1.1: #58, #29, #23, #32, #37, #18, #62, #21, #12, #64,
#65, #28 and the #63 audit fixes (CHANGELOG).

## Features

| Feature | Default | What it brings |
|---|---|---|
| `std` | yes | the async formatter, checker, `Filesystem`, block cache and device layer |
| `cli` | yes | the `mkfs-ext4` / `fsck-ext4` binaries |
| *(neither)* | — | `structs`, `layout`, `csum`, `features`, `params`, `journal`, `bytes` and the synchronous `read` path: what a UEFI driver links |

`default-features = false` used to leave the crate whole. As of 2.0.0 it leaves
the `no_std` core, so a library consumer that wants the formatter asks for
`features = ["std"]` explicitly.

## Verified

`tests/vm/` puts our output in front of a real Linux kernel in a throwaway VM,
through `stormcentral testhost boot` (#15, owner 2026-10-06), with no root
anywhere. `build-image.sh` runs under `sc-build` and comes out through
`SC_BUILD_OUT`. `init.sh` formats twelve configurations (ext2, ext3 and ext4
± journal, 1 KiB blocks, 4 KiB sectors, mmp, meta_bg, orphan_file, 128-byte
inodes, 16 MiB to 64 GiB lazy) and runs each through:

    e2fsck -fn + fsck-ext4 -fn -> loop mount rw -> write, mkdir, 300 files,
      unlink, 4 MiB -> unmount -> e2fsck -fn + fsck-ext4 -fn -> remount, read back

    SC_BUILD_OUT=tmp/ext4-verify.img SC_BUILD_OUT_TO=tmp/ext4-verify.img \
      sc-build 'tests/vm/build-image.sh tmp/ext4-verify.img'
    stormcentral testhost boot nanatest1 --image tmp/ext4-verify.img \
      --expect 'VERIFY PASS' --fail 'VERIFY FAIL' --timeout 900 \
      --url http://stormcentral.g8.lo

The check after the kernel's write is the one that counts. "Mounts read-write"
and "is writable" are different claims (stormblock#39), and only a completed
write proves the second. Passed on nanatest1, run 660773170b (kernel 7.2.8,
e2fsprogs 1.47.3, 69c45e4). Before the twelve, `init.sh` now also runs the
mounted-target guard (#55), superblock checksum repair (#58), orphan file
block repair (#32) and a kernel-shared xattr block (#35) on disposable loop
devices; plus kernel fast-commit replay (#21) and two bigalloc cases
(#12). Last passed as run f582e7b8b4 (kernel 7.3.6, e2fsck 1.47.4, 53d0e1a). `tests/verify-on-linux.sh` (ssh + root on its
host) is the older form, and sessions do not run it.

## Conventions

- Every on-disk structure carries a comment naming the e2fsprogs struct and
  field it mirrors. Offsets are asserted in tests, not assumed.
- No `unsafe`. Structures are encoded field by field in little-endian, never by
  casting a repr(C) struct over a buffer.
- Nothing in this crate reads or writes a path outside the device it was given.
