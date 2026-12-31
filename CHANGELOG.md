# Changelog

## [Unreleased]
<!-- New unreleased changes go here -->

### 2026-12-30

- **fix(fsck):** a group descriptor with impossible pointers is never restamped.
  `-y` gave it a valid checksum, after which `e2fsck` no longer turned to the
  backup and lost every file (#86). `-y` and `-n` now go on from a backup's
  superblock and descriptors, as `e2fsck` does after `ext2fs_check_desc`
  fails, and write only when every inode and block in use was found through
  them. With no sound backup of the same filesystem nothing is written. `-p`
  still halts.
- **feat(fsck):** a primary superblock that does not open is taken from a
  backup too (it was exit 8), except by `-p`; `fsck-ext4 -b BLOCK [-B SIZE]`
  and `fsck::check_backup` name the backup to use (#86).
- **fix(fs):** `Filesystem::open_with_backup` reads the descriptors after that
  backup, not the primary table, and clears their stale UNINIT flags and
  `itable_unused`, as `ext2fs_open2` does (#68). `reload` reads the same
  backup again. New: `open_with_backup_at`, `backup_block`,
  `Superblock::backup_descriptor_block_loc`.
- **fix(fsck):** the comparison with a backup superblock ignores
  `orphan_present`, which the kernel sets in the primary alone, as `e2fsck`
  does.

### 2026-12-02 — batch 1 (#63)

**Breaking** (the next release is 6.0.0): `recovery::recover` takes
`&mut Filesystem`; `Recovery` gains `fast_commit_records` and `Params`
gains `cluster_size`, `e2fsprogs` and `usage_types` (struct literals without
`..Default::default()` no longer compile); `format::default_orphan_file_blocks`
takes the block size, cluster ratio and release; `JournalSize` gains
`Megabytes`; `orphan::BadOrphanBlock` gains `Dirty`; `DirEntry::rec_len` is
`u32` (a whole 64 KiB block); the feature names `largedir`, `exclude_bitmap`
and `snapshot` are gone for e2p's `large_dir` and `snapshot_bitmap`; MSRV
is 1.85 (clap 4.6). Additive: `BlockDevice::read_uncached` (default
`read_at`), `FileDevice::open_read_only`, `params::is_usage_type`,
`params::profile_defaults`.

- **feat(format, fsck):** `-O bigalloc` and `-C` / `Params::cluster_size`.
  Geometry follows `ext2fs_initialize` (clusters per group, `-g` in
  clusters, `mke2fs`'s refusals), allocation is in clusters, and the
  journal and orphan file are rounded to clusters. fsck checks the bitmaps
  and `i_blocks` in clusters, finds a cluster two inodes share, and releases
  orphans in whole clusters. `tests/bigalloc_e2fsprogs.rs` compares six sizes
  and cluster sizes with `mke2fs`, and there are two VM cases. 1 KiB-block
  bigalloc is refused (#12).
- **fix(layout):** reserved blocks are taken from the device's block count
  before `ext2fs_initialize` trims a short last group, as it does (129 MiB
  at 4 KiB blocks: 1596, was 1651). Pinned to `mke2fs -n` at 15 sizes (#64).
- **fix(format):** journal extents are allocated as `ext2fs_fallocate`
  makes them: 32768-block extents, the extent leaf taken when the fifth is
  inserted, one cluster before the first, and the split root keeps its old
  extents in `i_block` slots 1–3. Compared with `debugfs` at 64 and 200 GiB
  (#65).
- **feat(fsck):** fast commits are replayed after the log, as `e2fsck`'s
  `ext4_fc_replay`. Range additions and deletions go through the inode's
  extent list into a rebuilt tree, split as libext2fs splits it. Inodes are
  spliced around `i_block` and their `i_blocks` recounted. Names are created
  and removed through `ext2fs_link` / `ext2fs_unlink` for linear and indexed
  directories, with leaf split, tree growth and directory growth. Then the
  summary counts, bitmaps and descriptor flags are written and the state is
  put back. A failed fast commit leaves `ERROR_FS | FC_REPLAY`, and the full
  check runs. Two places deliberately differ from `e2fsck` 1.47.3, which
  loses data at both: a symlink's creation is linked, and the log wraps
  before the fast-commit area, at the kernel's `j_last`. Tests: scan
  cases, replay, failure state, the feature gate, a byte differential
  against `e2fsck -fy`, and a VM case replaying the kernel's own fast commits
  (#21).
- **feat(params):** `Params::e2fsprogs` / `mkfs-ext4 --e2fsprogs` picks the
  release whose `mke2fs` output to reproduce: 1.47.4 (the default) or 1.47.3.
  The only difference is the orphan file's default size: 1.47.4 sizes it by
  the block size, and from 2Mi blocks an unparenthesised macro makes it two
  blocks. `E2fsprogs::parse` reads a `-V` line. The goldens are compared as
  1.47.3, and the differential tests format for the host's release.
  `tests/e2fsprogs/build.sh` builds a pinned 1.47.4 for them, and
  `build-image.sh` takes its `e2fsck` with `E2FSPROGS=DIR` (#28).
- **fix(format):** the default orphan file is rounded up to whole clusters, as
  `mke2fs` rounds it (3 GiB with 1 MiB clusters: 256 blocks, was 192) (#12).

#### The audit (#63)

Every source file was read against e2fsprogs 1.47.3/1.47.4 by five passes
(CLI/API, fsck, fs/read/structs, formatter, journal/orphan/MMP/fast
commit). What was fixed is below; what was not is filed as #66–#81.

- **fix(cli):** `mkfs-ext4` reads options as `mke2fs` does: `-b`/`-i`/
  `BLOCKS` with `k/m/g/t` suffixes and `0x` numbers (`strtoull`), `-O`
  repeated, `-T` usage types from `mke2fs.conf`'s table, `-j`, `-J size=`
  (MiB) and a bare `-J` block count, `-E` (lazy_itable_init,
  lazy_journal_init, assume_storage_prezeroed, discard, first_meta_bg,
  mmp_update_interval, hash_seed), `-F -v -D -K` accepted, `-e continue`,
  `-r 1`; `-c -l -d -M -o -S -z` refused by name. Usage errors exit 1. A
  missing image file with a size is created and a short one grown; without
  a size it is refused. `-n` opens read-only, or not at all for a file that
  does not exist. A size from the device is rounded down to whole pages.
  `-m` outside 0–50 is refused; a requested journal over the filesystem's
  half or outside 1024–10,240,000 blocks is refused before anything is
  written. `fsck-ext4` opens read-only unless it may write and accepts
  `-r -d -F -I -P`.
- **fix(fsck):** `itable_unused` and INODE_UNINIT no longer hide live
  inodes: a descriptor that disagrees is `itable-unused-wrong`, a name in a
  group's unused tail is `entry-in-unused-inodes` and, with `-y`/`-p`, the
  descriptors are fixed and passes 0–2 run again (`PR_2_INOREF_*`
  restart); `-y` used to free such files. Reserved inodes' blocks are
  claimed (quota, boot loader, bad blocks), so `-y` no longer frees them.
  Pass 2 walks a directory's mapped blocks, not `i_size` (a huge size hung
  it), and fixes `i_size` (`dir-size-wrong`). Pass 5 never writes a bitmap
  through a descriptor pointer it does not trust, clears the UNINIT flags
  when it writes one, and leaves uninit groups' bitmap checksums at 0.
  `deleted-but-linked` and `i-blocks-wrong` are repaired; directory hard
  links are found (`dir-hard-link`); link counts past 65,000 are 1 under
  `dir_nlink` (`dir-link-overflow`); project quota inodes are not orphans.
- **fix(fs, read, htree):** extent walks bound the depth and refuse a
  child at the wrong level (a self-referencing index exhausted memory);
  htree `count` past `limit` is corruption, not a panic; indexed lookup
  falls back to the linear scan for casefold, unknown hash versions,
  two-level trees and a hash run that crosses an interior node. An
  uninitialised block bitmap is synthesised with the group's own metadata,
  and only when the descriptor checksum vouches for the flag. The `no_std`
  reader bounds `read_inode`, reads directories by mapped blocks and
  skips unwritten extents.
- **fix(format):** past 2^32 − 1 blocks a 64bit filesystem has no resize
  inode (16 TiB to the meta_bg point carried one with no reserved blocks).
  Uninit groups' bitmap checksums are 0. Reserved inodes are written as
  `mke2fs` writes them (checked against all seven goldens): 3–6, 9, 10 and
  a journal-less 8 zeroed with `i_extra_isize` 0, inode 1 with three times,
  7 and 8 with all four. lost+found is at least two blocks. Without
  flex_bg a group with nothing but its own tables is BLOCK_UNINIT. A
  resize or journal inode of 2 GiB or more turns on `large_file`. An
  explicit journal size turns on `has_journal`. 1.47.4 caps the orphan file
  at 8 MiB. `compare` sees `i_extra_isize`, which times are set, and zero
  against stamped bitmap checksums.
- **fix(dirent, features):** a whole 64 KiB directory block's `rec_len` is
  stored as 65535 and read from 65535 or 0. `-O` lists are read as e2p reads
  them: e2p's names, any case, `FEATURE_C<n>`, blanks as separators, `+`
  and `-`, `clear`.
- **fix(recovery):** a descriptor naming more blocks than the log holds
  fails the replay instead of indexing past the journal map;
  `need_check_commit_time` is decided before the commit checksum, and an
  async commit's bad checksum ends the replay range without an error, as
  `recovery.c`; journals under 1024 blocks and superblocks claiming two
  checksum versions are refused.
- **fix(mmp):** the MMP block is read from the medium
  (`BlockDevice::read_uncached`): `FileDevice` reads a block device through
  an `O_DIRECT` handle as `ext2fs_mmp_read` does, and `CachedDevice` writes
  back and drops its copies first. A cached read showed a host its own
  claim and hid another's. `s_mmp_block` at the first data block is
  refused.
- **fix(orphan, fsck):** orphans are released in `e2fsck`'s order: the next
  link checked first; a block outside the filesystem or already free stops
  the release before anything of the inode is freed; the xattr reference is
  dropped for truncated orphans too, and a bad xattr header stops the
  release. With ERROR_FS the orphan file is left until after the check,
  where a block still holding entries is `orphan-file-block-dirty` and
  `orphan_present` over a clean file is cleared.
- **fix(fast_commit):** a corrupt leaf in a directory split fails the
  replay instead of reading past the block.

### 2026-12-02
- **fix(fsck):** `-fy` repairs a primary superblock checksum mismatch when a
  checksum-valid backup confirms its identity and layout; without one it
  writes nothing and exits 4. `-fn` remains read-only, and serious findings
  no longer advertise `-y` as a guaranteed repair. The disposable block-device
  VM checks a persisted file after repair (#58).
- **fix(layout):** the too-many-inodes-per-group retry restores the device's
  block count before shrinking the group, as `ext2fs_initialize` does; a
  4 KiB-block filesystem a few MiB past a 128 MiB group (129 MiB at 4 KiB
  sectors) was refused. Counts pinned to `mke2fs -n` 1.47.3 (#29).
- **fix(layout):** `-O sparse_super2` writes `s_backup_bgs` as `mke2fs` does
  (group 1 and the last group) and puts backups only there; `Filesystem`,
  fsck and the `no_std` read path honour `s_backup_bgs` on images made
  elsewhere. Additive: `layout::has_super_in`, `layout::sparse_super2_backups`,
  `Geometry::backup_bgs` (#23).
- **fix(fsck):** a full check reads every orphan file block. A block
  without `EXT4_ORPHAN_BLOCK_MAGIC` or with a stale checksum — what
  `ext4_init_orphan_info` refuses at mount — is `orphan-file-block-magic` /
  `orphan-file-block-csum` (fixable); `-y` rewrites it with empty slots,
  magic and checksum, `-n` writes nothing, `-p` halts. Additive:
  `orphan::bad_orphan_file_blocks`, `orphan::reinit_orphan_file_block`,
  `orphan::BadOrphanBlock`. VM case: corrupt block found, repaired, kernel
  mounts and reads a file written before (#32).
- **fix(layout):** under meta_bg with `first_meta_bg` > 0 each classic
  descriptor copy holds `min(first_meta_bg, desc_blocks)` blocks
  (`old_desc_blocks`, as ext2fs lays it out and flushes it), not the whole
  table; `Filesystem::desc_blocks_in_group` (fsck's claims) agrees. Additive:
  `Geometry::old_desc_blocks`. `meta_bg_e2fsprogs` adds a 64 GiB
  first_meta_bg 3 case for `e2fsck -fn` (#37).
- **fix(fsck):** a bad group descriptor checksum is repaired by `-y` and
  `-p` (restamped by the final flush, its fields unchanged, as `e2fsck`
  1.47.3 leaves it) and marked fixed; `-p` used to halt on it and `-y` to
  exit 4 after restamping it. The preen halt's `UNEXPECTED INCONSISTENCY`
  lines go to stderr, where `e2fsck` prints them (they were on stdout).
  `tests/fsck_cli.rs` compares the command line with real `e2fsck` side by
  side and pins the differences left (#18).
- **fix(format):** `-O fast_commit` lays out the journal as `mke2fs` does:
  a fast-commit area of the default journal's size over 64 after the log,
  inside the journal inode, `s_maxlen` covering both and `s_num_fc_blks`
  set, no journal feature (it used to set the flag with no area).
  `tests/fast_commit_e2fsprogs.rs` compares 4 MiB–1 GiB and `-J size=8`
  with `mke2fs -O fast_commit`. Additive: `journal::default_fc_blocks`,
  `JournalSuperblock::encode_with_fc_blocks`. Replaying a fast-commit log
  in fsck is still not done (#21).
- **fix(layout):** a last flex group with a single member (1, 17, 33…
  groups) leaves a flex-size gap between its block bitmap, inode bitmap and
  inode table, as `ext2fs_allocate_group_table`'s `table_offset` does (4 MiB
  at 1 KiB blocks: 34, 50, 66, not 34, 35, 36). Found by the fast_commit
  comparison; pinned to `mke2fs` at 4 and 133 MiB. With that gap the
  resize inode's double indirect block is placed from `mke2fs`'s goal
  (past group 0's unpacked tables), and `s_overhead_clusters` is written as
  `mke2fs` 1.47 writes it (metadata plus journal; it was 0), checked against
  every golden (#62).
- **test(vm):** an xattr block the kernel shares between four inodes, then
  two, checks clean in `e2fsck` and `fsck-ext4`; `mke2fs -d` 1.47.3 does not
  share blocks (#35).
- **feat(examples):** `formatscale` takes `--features` and reports the bytes
  written (#30).

### 2026-12-01
- **docs:** Remove unverified e2fsprogs 1.47.4 behavior claims from the
  October and November research notes; retain the upstream release-note link
  and #28's reference-update context (#56, #57).

## [v5.1.2] — 2026-12-30

Patch release of #88 on v5.1.1, from branch `release/5.1`.

### Fixed
- **fix(format):** `resize_inode` on a filesystem too small to reserve
  descriptor blocks (under 16 MiB at 4 KiB blocks) left inode 7 empty. Growing
  such a filesystem past 8 GiB, the kernel logged "corrupted/inconsistent
  resize inode" and marked it as having errors. Inode 7 now has its double
  indirect block, as `ext2fs_create_resize_inode` makes it. Compared with
  `mke2fs` at 1 to 16 MiB, and the kernel VM grows 1, 4 and 16 MiB ones to
  10 GiB online (#88).

## [v5.1.1] — 2026-11-29

Patch release of the verified fixes for #43–#48 and #55.

### Added
- **feat(device):** `device::Prefix<D>` (re-exported at the crate root): the
  first `size` bytes of a device as a device of its own, refused when the
  device is smaller, every read, write and `write_zeroes` past `size`
  `OutOfBounds`. Formatting through it lays down a filesystem smaller than
  its device and touches nothing past it (#46).

### Fixed
- **fix(cli):** on Linux, `mkfs-ext4` and repairing `fsck-ext4 -y/-p/-a`
  hold an exclusive block-device open through the operation. The kernel
  refuses mounted or otherwise claimed block targets before any write;
  inaccessible targets remain refused. The disposable kernel VM checks
  mounted refusal without filesystem changes and successful unmounted
  formatting and repair (#55).
- **fix(read):** the `no_std` `read::Ext4::read_dir` (and so `lookup` and
  `read_file`) walks each directory block with `dirent::parse_block`, the
  parser `Filesystem::read_dir` uses. A name longer than its own `rec_len`
  used to be read with the next record's bytes as part of it, so a damaged
  or crafted directory could list a name that is not on disk. It is now
  `Error::Corrupt`, as it is to `Filesystem` (#48, finding `e829f511800a`).
- **fix(layout):** `-g` / `Params::blocks_per_group` and `-i` /
  `Params::inode_ratio` are bounded as `mke2fs` bounds them, in planning,
  before any device write. Blocks per group must be a multiple of 8 and
  between 256 and `8 × block size` (one block bitmap's bits): `-b 1024 -g
  16384` used to be accepted and the group overran its bitmap. The inode
  ratio must be 1024 to 67108864: `-i 0` used to divide by zero. `-g 0` is
  the default, as it is to `mke2fs` and `ext2fs_initialize` (it used to
  divide by zero too). Each bound checked against `mke2fs -n` 1.47.3 (#47,
  finding `b149e6d4977b`).
- **fix(cli):** `mkfs-ext4 DEVICE BLOCKS` formats `BLOCKS`. The count used
  to reach only the `-n` preview; the real format planned from the whole
  device, so `mkfs-ext4 -b 4096 image 16384` formatted all of a larger image
  and wrote metadata past the range asked for. Now one size serves the
  preview and the format, and the format runs over a `Prefix` of that size,
  so every byte after the filesystem is left as it was. The count is read as
  `mke2fs`'s `parse_num_blocks2` reads it: blocks of the `-b` size, 1 KiB
  without `-b` (the preview used to assume 4 KiB), or a `s`/`K`/`M`/`G`/`T`
  suffix. A size past the device is refused ("Filesystem larger than
  apparent device size") and nothing is written; `mke2fs` asks instead, or
  grows a regular file. The preview takes the device's sector size as a
  floor under `--sector-size`, as the format does (#46, finding
  `9bfee0c81803`).
- **fix(cache):** `CachedDevice` keeps a write-back run's blocks resident
  and dirty until the device has accepted the write that carries them. A
  failed or cancelled device write during `flush` or eviction used to drop
  the dirty state first, so a later `flush` could succeed with the device
  still holding old bytes, and eviction discarded the only copy. Now the
  error surfaces, every acknowledged block stays readable and scheduled, and
  the retry writes exactly the runs left. `write_zeroes` passes to the device
  before it drops or zeroes cached copies, for the same reason (#43, finding
  `4023fa887fa7`).
- **fix(read):** the synchronous `read::Ext4` honours `meta_bg` and
  `first_meta_bg`: a group's descriptor is read from the block that holds
  it, in its own meta block group when distributed, instead of from a
  contiguous table after group 0. An inode past the first meta block group
  of a meta_bg image read garbage or failed. `open` checks that the last
  classic and the last distributed descriptor block are both readable (#44,
  findings `6224225bbf29`, `efc124177580`). It also takes the descriptor
  size from `Superblock::desc_size` (32 bytes without `64bit`), as
  `Filesystem` does.
- **fix(format):** lazy inode-table initialisation zeroes the part of each
  table in use (the inodes before `bg_itable_unused`), as `mke2fs`'s
  `write_inode_tables` does, instead of skipping every table but group 0's.
  Without descriptor checksums (ext2, ext3, ext4 with neither
  `metadata_csum` nor `uninit_bg`) nothing vouches for an unwritten tail, so
  that is the whole table: on reused storage the old inode records used to
  survive in a table that looked live (#45, finding `98c0cd3f8e21`).

### Added
- `Superblock::descriptor_block_loc`, `desc_block_is_distributed`,
  `group_has_super` and `group_first_block` (no_std): descriptor placement in
  one place for the async and the sync reader (#44).

## [v5.1.0] — 2026-11-21

Review findings #41 (`src/fs.rs`) and #42 (`src/fsck.rs`), with the two gaps
the first build of them found (#49, #50). Additive: `Filesystem::map_block`
and `fs::Mapping` are new; nothing is removed or changes signature.

### Fixed
- **fix(fsck):** pass 3 builds the directory tree from ordinary names, not
  from each directory's own `..`: a directory whose name was removed is
  `disconnected-directory` (it was "reachable" through itself), its link
  count is not lowered, and a `..` naming the wrong parent is
  `parent-mismatch`, which could not be found before (#42, finding
  `2f81571e62c4`).
- **fix(fsck):** repair frees nothing after an incomplete scan: an
  unwalkable block map, or inodes skipped on a descriptor that failed its
  checksum, leave the block (and inode) bitmaps and the free counts reported
  and unrepaired; an unreadable directory block leaves link counts unset. A
  directory whose extent tree cannot be mapped is `dir-block-unreadable`, no
  longer an error that ends the check (#42, finding `f771adccb6ac`).
- **fix(fsck):** repair corrects a wrong extended-attribute block
  `h_refcount` to the inodes found and restamps its checksum, as `e2fsck -y`
  does (#42, finding `5319d3d2a7d9`).
- **fix(read):** `read::Ext4::open` reads the last block of the descriptor
  table, so a table past the end of the device is refused at open as
  `Filesystem::open` refuses it (a `BlockReader` has no size to compare
  with); #41's geometry test caught the gap (#49).
- **fix(structs):** `Superblock::check_geometry` lets a bare superblock
  (no blocks claimed, first data block 0) through with no groups, as it
  opened before #41: stormblock's image builder opens one to stamp it
  (`tests/strict_sector.rs`, #49).
- **fix(fs):** an unwritten (preallocated) extent reads as zeroes through
  `Filesystem::read_file`, not as whatever its block still holds, and holds
  no entries for `read_dir` (#41, finding `24146537d73e`). New
  `Filesystem::map_block` answers the physical block and whether it is
  unwritten (`fs::Mapping`); `resolve_block` still answers the allocation,
  for writers and the checker. The sync `read` path already did this.
- **fix(fs):** extent lookup checks each node's entries against `eh_max` and
  the node's size, the root's depth against `EXT4_MAX_EXTENT_DEPTH`, and
  each child's depth against its parent's: an oversized header or a cyclic
  index is a corruption error, not a panic or an endless loop (#41, finding
  `2fc889627985`).
- **fix(fs):** `lookup` of `.` and `..` in a hash-indexed directory reads
  them from the htree root, so `/dir/../x` works once `dir` is indexed (#41,
  finding `365c10e717d1`).
- **fix(fs):** `Superblock::check_geometry` refuses a superblock whose block
  or cluster shift, blocks or inodes per group, inode or descriptor size,
  group count or descriptor table cannot be walked, as `ext2fs_open2` does.
  `Filesystem::open`, `open_with_backup`, `reload` and `read::Ext4::open`
  call it, so a corrupt image is an error instead of a division by zero or a
  shift overflow; fsck stops after pass 0 on `zero-geometry` /
  `bad-inode-size` (#41, finding `4af102b848bc`).

## [v5.0.0] — 2026-11-20

### Fixed
- **fix(mmp):** a stale MMP lease can no longer overwrite its replacement
  (#40, review finding `7546ce404b6c`). `MmpLease::heartbeat` and `release`
  read the block first and write only if it is still what the lease last
  wrote; otherwise they write nothing and answer `MmpRefusal::Lost`. A
  heartbeat advances the sequence (wrapping past `SEQ_MAX` to 1; a checker's
  stays `SEQ_FSCK`) instead of rewriting the claim's, which another host's
  `acquire` reads as a dead holder.

### Breaking
- `MmpLease::heartbeat` takes `&mut self`; `heartbeat` and `release` return
  `Result<Result<(), MmpRefusal>>`; `MmpRefusal` gains `Lost` and is
  `#[non_exhaustive]`. No consumer calls the MMP API (checked 2026-11-20).

### Added
- **test:** an fsck repair on a meta_bg filesystem over several descriptor
  blocks restores descriptors in three meta block groups and changes no
  other block (#40, review finding `e714fcdaac12`, which #33 had fixed in
  v4.1.3 after the reviewed commit 1e0dadd).

### Documentation
- **docs:** the slide on stormblock's second culprit (and its narration)
  says `logical_sector_size()` was *never overridden*, so the trait's default
  answered 512 — what happened, and no longer a stub-sweep marker (#38). The
  v1.0.0 entry's note on journal replay reworded for the same reason. No code
  change. The slide PDF keeps the old wording until the deck is re-rendered.
- **docs:** #39 (the stub sweep's finding in `narration/slide28.txt`, read
  at 3cf3a03) was the same sentence; 8569c72 already reworded it. No marker
  remains in the repo (`git grep`), sc-build on 8569c72 passed.

- **docs:** consumer pins checked against the consumers' manifests (#36):
  stormblock and fio-ext4 are on `v4.1.3`; stormblock-registry's lock is
  still on `v4.1.1`. CLAUDE.md open-issue list adds #36, #37. No code has
  changed since v4.1.3.
- **docs:** consumer pins refreshed (fio-ext4 and stormblock are on the
  `v4.1.1` commit, #31); CLAUDE.md open-issue list brought up to date.

## [v4.1.3] — 2026-11-07

### Fixed
- **fix:** `Filesystem::flush_group_descs` / `flush_primary_group_descs`
  write the descriptor table where meta_bg puts it (#33, stormblock#512).
  They wrote the whole table after every backup superblock, so under
  meta_bg (automatic past ~192 TiB at 4 KiB blocks, or `-O meta_bg` with
  more than one descriptor block) the first flush overwrote bitmaps and
  inode tables: fio-ext4's `Volume::flush`, orphan release and fsck repair
  all went through it. Now as `ext2fs_flush2`: the classic blocks (below
  `first_meta_bg`) after each superblock copy, each meta block group's
  block to its first, second and last group. Reading honours
  `first_meta_bg` the same way. Meta block groups' blocks are encoded one
  at a time instead of a whole-table buffer. Tests: a flush after a format
  changes no byte (classic, meta_bg, `first_meta_bg` 1), a changed
  descriptor reaches all three copies, and `tests/meta_bg_e2fsprogs.rs`
  (16 and 64 GiB meta_bg, flushed, `e2fsck -fn` clean).
- **fix:** an unused variable left by the #33 change (rustc warning,
  clippy `-D warnings`).

## [v4.1.2] — 2026-11-07

### Fixed
- **fix:** fsck pass 1 counts an inode's extended-attribute block
  (`i_file_acl`) toward its `i_blocks` and marks it in use, once per block
  however many inodes share it (#25; stormblock#86, stormblock#293). Inodes
  with SELinux labels or ACLs spilled into a block no longer report
  `i-blocks-wrong`, nor pass 5 the blocks as free; `e2fsck` found those
  images clean. The block is checked as `e2fsck`'s `check_ext_attr` does
  (new findings `xattr-block-bad`, `xattr-block-csum`,
  `xattr-block-out-of-range`, `xattr-refcount-wrong`). Tests: a shared
  block, an uncounted one, wrong refcounts, a bad block; and
  `tests/xattr_e2fsprogs.rs`, attributes written by `debugfs ea_set` that
  real `e2fsck -fn` and this checker both find clean.

### 2026-10-13
- **chore:** tag `v4.1.1` pushed on the release commit 14d5af8 (#20); the
  README's pin resolves. Verified there under sc-build first: build, every
  suite, clippy `-D warnings` on both feature sets, `formatscale 256
  --check`. Consumers pinned to older tags were told (stormblock#300,
  fio.ext4.rs#15, stormcos#552).

### 2026-10-10
- **docs:** refreshed from the code since 2026-10-02. README's consumer list
  names every consumer and the tag it pins — stormuefi (`v3.0.0`, no_std
  `read` path), stormcos `tools/fs-scale` and fio-ext4 (`v4.1.0`),
  stormblock (`v3.0.0`), stormblock-registry through fio-ext4 (#13). The
  `-O` flag notes `sparse_super2` is not yet honoured (#23). A duplicated
  line in the fsck section is gone. CLAUDE.md: consumers, the untagged
  v4.1.1 (#20), the open issues, and two stale "in progress" marks (#8, #11).

## [v4.1.1] — 2026-10-07

Two checker fixes; nothing in the API changes. `fsck`'s block map is held as
runs (#11): a forced check of a fresh 256 TiB filesystem adds 256 MiB, not
8 GiB, and 1 PiB can be checked. And `fsck` no longer reports a bad checksum
on an htree directory root the kernel wrote (#15), found by the new kernel
verification VM (`tests/vm/`).

### 2026-10-07
- **fix:** `fsck` no longer reports a bad checksum on an htree directory's
  root block that the kernel wrote (#15). A directory block's checksum tail
  is found the way e2fsprogs' `__get_dirent_tail` finds it — the entries'
  `rec_len` chain must land on it — not by the shape of the last twelve
  bytes, which an htree root can keep from the leaf it was made from. A
  block without a leaf tail is then checked as an htree node against its
  `dx_tail` (`ext2fs_dx_csum_verify`), which pass 2 did not check before.
  Found by the new kernel verification VM: real `e2fsck -fn` was clean.
- **test:** `tests/vm/` — the kernel verification image for `stormcentral
  testhost boot` (#15): dev's kernel and a busybox initramfs with e2fsck and
  our binaries; formats twelve configurations, checks each with `e2fsck -fn`
  and `fsck-ext4 -fn`, loop-mounts read-write, writes, unmounts, checks
  again, remounts and reads back. Prints `VERIFY PASS` / `VERIFY FAIL`.
- **docs:** README "Status" and CLAUDE.md "Verified" describe the VM check
  and its commands; `tests/verify-on-linux.sh` (root on its host) is the
  older form.
- **docs:** README gives #11's measurement: a forced check adds 256 MiB at
  256 TiB and 1.0 GiB at 1 PiB (8 GiB and 32 GiB of bitmap before).

### 2026-10-06
- **perf:** `fsck`'s block map is held as runs of used blocks, not one bit
  per block of the device (#11). It was 8 GiB at 256 TiB and 32 GiB at
  1 PiB; it now grows with the runs in use, as `e2fsck`'s rbtree bitmaps
  have since 1.42. Pass 0 claims inode tables and superblock/descriptor
  areas as ranges, and pass 5 builds each group's expected bitmap from a
  range query. Findings and repairs are unchanged.
- **chore:** `examples/formatscale.rs --check` prints the peak RSS after the
  check and its growth over the format's.

## [v4.1.0] — 2026-10-06

Journal replay and orphan release before the passes (#7), matching
`e2fsck`. Backward-compatible: new modules (`recovery`, `orphan`) and
methods; notes are a new kind of finding that leaves exit codes as `e2fsck`
leaves them.

### 2026-10-06
- **feat:** `fsck` replays the journal before it checks, as `e2fsck` does
  (#7). New `recovery` module: `jbd2_journal_recover`'s three passes (scan,
  revoke, replay), descriptor tags in all four layouts (32/64-bit, csum v2,
  csum v3), escaped blocks, revoke records, wrap-around, and every
  descriptor, revoke, commit and data checksum verified as the kernel
  verifies it. Afterwards the journal is empty and restarted past its last
  transaction, the filesystem is reloaded (`Filesystem::reload`, new) and
  `needs_recovery` is cleared. A bad data block is skipped, a torn commit
  ends the replay before it, and either marks the filesystem not clean so the
  full check runs. A journal the kernel aborted (`s_errno`) marks the
  filesystem as having errors. Journal data with `needs_recovery` clear is
  `e2fsck`'s `PR_0_JOURNAL_RUN`: replayed by `-y`, a stop for `-p`.
- **feat:** `fsck` releases orphan inodes after pass 0, as `e2fsck`'s
  `release_orphan_inodes` does (#7). New `orphan` module: the `s_last_orphan`
  chain, then the orphan file's slots. An unlinked orphan's blocks, xattr
  block reference and inode are freed; a linked one is truncated to its
  size, through extent trees (emptied nodes freed, a tree cut to nothing
  made a leaf again) or indirect maps. Bitmaps, descriptors and free counts
  follow. With errors recorded the chain is dropped unwalked, as in
  `e2fsck`; on bigalloc the orphans are left (#12).
- **feat:** Both are reported as notes: `Problem::is_note`, `NOTES`,
  `FsckReport::notes()`. A note is neither a problem left nor a repair, so a
  replay or a release alone exits 0, as with `e2fsck`. `fsck-ext4` prints
  them first, `DEVICE: recovering journal: …`, `DEVICE: Clearing orphaned
  inode …`. A read-only check does neither and notes the skipped replay.
- **fix:** A repair or preen no longer runs beneath a journal that needs
  recovery (#7). A journal that cannot be replayed here (external,
  `fast_commit`, unknown features, a corrupt journal superblock) is a Serious
  problem and nothing is written: the next mount's replay would undo any
  repair made under it.
- **test:** `tests/journal_e2fsprogs.rs`: logs written by `debugfs` (`jo`,
  `jw`, `jc`, with and without checksums, revokes, an uncommitted tail, ext3
  and ext4, 1 KiB and 4 KiB blocks) and orphans set by `debugfs`, repaired by
  real `e2fsck -fy` and by this checker, the images compared block by block,
  and ours checked clean by `e2fsck -fn`. Skipped where e2fsprogs is absent.

## [v4.0.0] — 2026-10-06

Released for #14: consumers pinned to `v3.0.0` still format with the
non-streaming formatter (about 18 GiB at 256 TiB, 1 PiB out of memory at
32 GiB). Major because `FsckReport` and `FsckOptions` gain public fields and
a clean filesystem is now skipped unless forced. The dated entries below are
the detail.

### Breaking
- `fsck` skips a clean filesystem unless forced, as `e2fsck` does (#6).
  `FsckReport` gains `scope` and `preen_halted`; `FsckOptions` gains `preen`.
  A struct literal naming every field must add them.

### Added
- `CheckScope`, `FsckOptions::force(bool)`, `e2fsck`'s `check_if_skip`
  reasons (#6).
- `fsck-ext4` takes `e2fsck`'s command line: `-p`/`-a` preen, `-C`, `-t`;
  usage errors exit 16 (#8). `FsckOptions::preen()`, `FsckOptions::writes()`.
- `examples/formatscale.rs`, with `--check` (#10, #9).

### Fixed
- `format()` memory no longer grows with the group count: 20 MiB at 256 TiB,
  71 MiB at 1 PiB (#10).
- `Params::concurrency` is honoured (#10).
- The default inode count no longer wraps at 256 TiB; it is capped and
  rounded as `mke2fs` does, and equals real `mke2fs -n` 1.47.3 at 256, 300
  and 1024 TiB (#9). A layout whose group 0 cannot hold the reserved inodes
  is refused.
- A repairing full check records `s_state`, `s_lastcheck` and `s_mnt_count`
  as `e2fsck` does (#6).

### 2026-10-06
- **feat:** `fsck-ext4` takes `e2fsck`'s command line (#8). `-p`/`-a` preen:
  repair what `e2fsck -p` repairs without asking (link counts, bitmaps, free
  counts) and, on anything else, repair nothing, mark the superblock as having
  errors and exit 4 with `e2fsck`'s "UNEXPECTED INCONSISTENCY; RUN fsck
  MANUALLY". `-C fd` is accepted and ignored, `-t` prints the time taken.
  Library: `FsckOptions::preen` / `FsckOptions::preen()`,
  `FsckOptions::writes()`, `FsckReport::preen_halted`.
- **fix:** A usage error exits 16, `e2fsck`'s `FSCK_USAGE`, not clap's 2,
  which to an `e2fsck` caller means "errors corrected, reboot" (#8).
  `--help` and `-V` still exit 0. `e2fsck`'s flags this checker cannot honour
  (`-b -B -c -D -E -j -k -l -L -z`) are refused by name with 16. More than one
  of `-p`/`-a`, `-n`, `-y` exits 8 with `e2fsck`'s message.
- **refactor:** Pass 4 decides its link-count repairs before writing any, so
  a preen that stops leaves the filesystem as it found it.
- **fix:** The default inode count no longer wraps at 256 TiB (#9). The
  ratio's answer, `bytes / ratio`, was cast to 32 bits: exactly 2^32 at
  256 TiB and the huge class's 64 KiB ratio, so 0, which left 8 inodes per
  group (16 M inodes in all). It is now capped at 2^32 − 1 as `mke2fs` does
  with `64bit` (refused without it: "too many inodes, raise the inode
  ratio"), and, as `initialize.c`'s `ipg_retry` does, inodes per group are
  lowered until the rounded total fits 32 bits: 2032 per group
  (4,261,412,864) at 256 TiB, 496 (4,160,749,568) at 1 PiB. An explicit
  `inodes_count` is floored at 12, `ext2fs_initialize`'s minimum. The counts
  equal real `mke2fs -n` (1.47.3) at 256, 300 and 1024 TiB, and a 256 TiB
  format now passes a forced check with no problems.
- **fix:** A layout whose inodes per group cannot hold what group 0 must
  (inodes 1–11, 12 with `orphan_file`) is refused. This is why `fsck` found
  the wrapped 256 TiB filesystem not clean: the formatter writes all of them
  into group 0, so at 8 per group inodes 9–11 sat in group 0's table and
  bitmap while their numbers belong to group 1, and group 0's free-inode count
  underflowed.
- **test:** `examples/formatscale.rs` takes `--check` to run a forced check of
  the formatted filesystem and fail unless it is clean.

### 2026-09-27
- **perf:** `format()` memory no longer grows with the group count (#10). It
  used to build every group's bitmaps (8 KiB a group at 4 KiB blocks) and the
  whole descriptor table before writing anything: 17.6 GiB RSS at 256 TiB,
  and 1 PiB didn't fit in 32 GiB. Now each group's bitmaps are built,
  written and dropped as the group is written, and the descriptor table is
  written 256 descriptor blocks at a time to every copy (classic and
  meta_bg). The image is byte-identical whatever the chunk size.
  `examples/formatscale.rs` (new) measured it on dev.g8.lo, on a sparse device
  with lazy itable init on a zeroed medium. Peak RSS less the stored metadata:
  3.5 MiB at 1 TiB, 20 MiB at 256 TiB (was 17.6 GiB total), 71 MiB at 1 PiB
  (was out of memory at 32 GiB; now 8.4 M groups in 149 s).
- **fix:** `Params::concurrency` is honoured. It was documented as bounding
  the groups in flight, but the formatter ignored it and always used twice
  the available parallelism (capped at 64). Zero is taken as one.
- **docs:** Filed #11: `fsck`'s pass-1 block map is one bit per block (8 GiB
  at 256 TiB). The comment calling that "the same trade e2fsck makes" is
  stale, since `e2fsck` uses extent bitmaps.
- **docs:** Third pass against the code since 2026-09-18 (no code change since
  the last pass). The README's `fsck-ext4` section now says the four flags
  are the whole command line: `e2fsck`'s `-p` / `-a` / `-C` are refused as a
  usage error that exits 2 rather than 16, so `fsck.ext4` doesn't belong in a
  boot path until #8 is fixed. CLAUDE.md's work plan lists #8.
- **docs:** Docs re-checked against the code since 2026-09-18, now that #6
  has landed. The README, `fsck` rustdoc and `fsck-ext4` help match the code:
  the skip rules, `CheckScope`, `FsckOptions::force` / `repair()`, the output
  lines and exit codes. The README now also gives the `DEVICE <reason>, check
  forced.` line, and says the skip is on `main` for 4.0.0 while the `v3.0.0`
  tag it tells readers to pin still runs every pass. No new gaps: the one open
  doc/code difference, no journal replay or orphan release, is #7.
- **BREAKING:** `fsck` skips a clean filesystem unless forced, as `e2fsck`
  does (#6, owner decision: match `e2fsck`). `FsckOptions::check_only()`
  without `force` now returns a skipped report for a filesystem that is clean
  and not due; `FsckReport` gains a public `scope` field.
- **feat:** A check falls due for `e2fsck`'s `check_if_skip` reasons, in its
  order and wording: errors recorded or anything pass 0 finds, not cleanly
  unmounted, primary superblock features/size/UUID different from the first
  backup (repairing only), `s_max_mnt_count` reached, last-check time more
  than a day in the future, `s_checkinterval` elapsed. Two more, erring
  towards checking: journal needs recovery, orphans pending. `CheckScope`
  (`Forced` / `Due(reason)` / `Skipped { next_check }`) and
  `FsckOptions::force(bool)` are new.
- **feat:** A skipped check reports its counts from the superblock and, when
  repairing, first updates the superblock's free counts from the group
  descriptors. `fsck-ext4` prints `DEVICE: clean, N/M files, A/B blocks`, with
  `(check in N mounts)` / `(check after next mount)` near the limit, or
  `DEVICE <reason>, check forced.`
- **fix:** A repairing full check records itself as `e2fsck` does: `s_state`
  valid when nothing is left wrong (not valid otherwise), `s_lastcheck` now,
  `s_mnt_count` zero. Marking an uncleanly unmounted filesystem clean counts
  as a correction (exit 1). It used to touch the superblock only when a pass
  repaired something, so a filesystem left invalid stayed invalid.
- **docs:** Second pass over the docs against the code since 2026-09-18 (no
  code change since v3.0.0). Every CLI option, default, exit code, the cache
  defaults and the `read` API matched. The README's `cargo test` suite list
  now names the journal-floor suite as CLAUDE.md does. No new gaps beyond #6.
- **docs:** Documentation refreshed from the code. No code has changed since
  v3.0.0. README: the dependency example pins `v3.0.0` with
  `default-features = false, features = ["std"]` (it still said `v1.0.0`);
  added a feature table, the `no_std` `read` path with `ReadError`, the
  `mkfs-ext4` / `fsck-ext4` options and exit codes, and a note that
  `verify-on-linux.sh` needs root on its host while `cargo test` does not.
  Rustdoc: the crate docs said `Params::sector_size` "wins over whatever the
  device says", which has been false since 2.2.1 (it is a floor, and the
  device's sector wins when larger). `Params::sector_size` now says so too,
  and the module table lists every module. CLAUDE.md: the checkout path, how
  the crate ships, and the stormblock integration marked done (stormblock
  pins v3.0.0 and stormblock#39 is closed). `fsck-ext4 -f` /
  `FsckOptions::force` is documented but never read, so every check is a full
  one. Filed as #6.

## [v3.0.0] — 2026-09-06

### Breaking
- **read:** `BlockReader::read_at` returns `Result<(), ReadError>` instead of
  `Result<(), ()>`. `ReadError` carries the device's own status word — an
  `EFI_STATUS`, an errno — as the opaque number it is, and
  `Error::DeviceRead` now carries it alongside the offset, which is what a
  firmware log can print. Implementors return `ReadError::new(status)`, or
  `ReadError::default()` with nothing to say. (The `()` error had been
  covered by a clippy `allow`; it is now a type, and the `allow` is gone.)

### Changed
- **refactor:** clippy clean under `-D warnings` for both the `std` build
  (all targets) and the `no_std` core. Real changes, not suppressions: the
  fsck parent-mismatch check compared the same pair twice (`eq_op`, an
  error); `read_inode_data` filled holes with `iter::repeat_n`, stable only
  in 1.82 against a 1.75 MSRV; the software crc32c is compiled where it is
  used (`no_std`, and the host test that holds it to the accelerated one)
  rather than being dead under `std`; identical csum-seed branches merged; a
  type alias for the placement cache; the half-MD4 rounds use
  `rotate_left`; three imports the `no_std` core never used are gone.

### Verified
- On a 4 KiB-sector appliance the template formats still failed after
  2.2.2, at the same offsets. That fault was never in this crate: the
  offsets and lengths were whole blocks, and the drive layer underneath was
  handing a malloc'd buffer to an `O_DIRECT` fd (stormblock `SasDevice`,
  fixed in stormblock 3e507e1). The whole-block rule here stands, and the
  `MemDevice::strict` tests are what prove it.

## [v2.2.2] — 2026-09-06

### 2026-09-06
- **fix:** `flush_superblock` and `read_superblock_raw` address the block
  holding the superblock through the device, not through `read_block`, whose
  bounds check trusts the superblock's own `blocks_count`. A bare superblock
  being stamped — magic and block size, count zero, as stormblock's image
  builder writes for a golden — could not be written back in 2.2.0/2.2.1:
  "block 0 is past the end of the 0-block filesystem". Test added.

## [v2.2.1] — 2026-09-06

### 2026-09-06
- **fix:** the device's sector is a floor a caller cannot lower (#5, second
  fault). A per-format `sector_size` below the device's own was honoured, so a
  storage engine passing its API's `lba: 512` through for a volume that
  reports 4096 got a 1 KiB-block filesystem on a device that cannot write
  1 KiB — which is why a 256M template chose 1024 while 1024M and up chose
  4096 and still failed on the sub-block writes fixed in 2.2.0. `format` now
  takes the larger of the device's sector and the parameter; an explicit
  block size below the device's sector is refused up front.

## [v2.2.0] — 2026-09-06

### 2026-09-06
- **fix:** a device enforcing its 4096-byte logical block refused the
  sub-block I/O this crate issued at aligned offsets — the 1024-byte
  superblock at byte 1024, the reserved inodes one at a time, an inode read
  or written on its own (#5; fio.ext4.rs#4 is the read side). A loop device
  had hidden it with a kernel read-modify-write. Not fixed with a wrapper that
  does the same: `Geometry` already guarantees a block is never smaller than
  a sector, so every device operation is now a whole filesystem block at a
  block boundary. The formatter writes block 0 as boot area plus superblock,
  pads backup superblocks to their block, and gathers the reserved inodes
  into their inode-table blocks; `Filesystem` reads and writes the block an
  inode or the superblock lives in, and `open` reads whole sectors before the
  block size is known. `fsck` re-reads the superblock through the new
  `Filesystem::read_superblock_raw`.
- **feat:** `MemDevice::strict(size, sector)` — an in-memory device that
  refuses any read or write that is not whole sectors at a sector boundary,
  the behaviour of the real device. `tests/strict_sector.rs` formats every
  profile on it at 4 KiB and 512-byte sectors, proves the image identical to
  a permissive device's, checks it, and round-trips inode and superblock
  writes through it.
- **docs:** README explains the whole-block rule; `BlockDevice::read_at` and
  `write_at` state the promise an implementation may rely on.

### 2026-09-02
- **docs(presentation):** performance direction in the narration, using
  slidemaker v0.4.0's emotion graph: the open starts low, the three wasted
  days carry `[regret]`/`[frustration]`, the turn gets `[relief]`, the wins
  get `[pride]`, and the close lands on `[warmth]`. Unmarked sentences take
  the LLM's per-sentence emotion reading, modeled on a human presenter.
- **docs(presentation):** the cloned voice sounded stuffy and flat. Measured
  the speaker references: `speaker.wav` carries 25 dB less relative energy
  above 3 kHz than `eref1.wav` — a muffled reference is cloned into every
  word. Switched `CLONE_REF` to `eref1.wav` and widened the expression dials
  (`EMO_GAIN` 2.2, `E_EXPAND` 0.15:1.0, `SM_TEMPO` 0.84:1.08).

### 2026-09-01
- **docs(presentation):** narration catches up with the 36-slide deck for the
  video re-render — three new scripts (the phantom journal, the write-amplification
  measurement, the release ledger), the tail renumbered 33→36, and the stats
  narration updated to twenty thousand lines / two hundred and twenty nine
  tests. `slidemaker.conf` bumped to `SLIDES=36`.

### 2026-08-31
- **docs:** README gains a Presentation section linking the PDF and HTML deck
  in `docs/presentation/`, and the copy in the presentations repo.
- **docs(presentation):** three "Since this talk" epilogue slides — the phantom
  journal (#3, fixed in v2.0.2), the 280× write-amplification measurement and
  `CachedDevice` (#4, v2.1.0), and a release ledger through mkfs-ext4 v2.1.0 /
  fio-ext4 v1.5.0. Stats refreshed to 20k lines, 229 tests, 24 releases. Slide
  counters now number each slide statically, so a printed page shows its own
  position instead of the slide the browser was on. First PDF render of the
  deck committed at `docs/presentation/ext4-rust.pdf` (36 pages, headless
  Chrome, the deck's own `@page` geometry). The slidemaker production tree
  (narration, frames, voice) still reflects the 33-slide deck the video was
  produced from; a re-render needs narration for the three new slides.

## [v2.1.0] — 2026-08-27

### Fixed
- **fix:** vendor the golden reference images the gitignore silently kept out.
  The blanket `*.img.*` rule caught `tests/golden/*.img.gz`, so only the
  `.dump` files were ever tracked and every fresh clone failed
  `golden_compare` with "No such file or directory" — the references existed
  only on the machine that recorded them.

### Added
- **feat:** `cache::CachedDevice` — a write-back block cache over any
  `BlockDevice` (#4). sbregistry measured ~280x write amplification placing a
  9.7 MB file and ~1065x placing a 55 MB one through fio-ext4 over NVMe/TCP,
  because every few KiB of payload re-read and re-wrote the same bitmap,
  inode-table, extent-node, group-descriptor and superblock blocks, with the
  device as the only metadata cache. The wrapper holds a bounded LRU of blocks:
  reads are served from cache with misses fetched as coalesced contiguous
  runs, writes are absorbed as dirty bytes costing no device I/O until
  eviction or `flush()` — sub-block valid/dirty tracking means even a partial
  write to an uncached block pays no read-modify-write read — and write-back
  coalesces device-contiguous dirty blocks into single writes. `CacheStats`
  counts what reaches the device.
  Write-back durability is by design lazy between sync points — the measured
  consumer discards torn builds and flushes before sealing; a consumer that
  needs every `write_at` durable must not wrap its device in this.

## [v2.0.4] — 2026-08-23

### Fixed
- **fix:** restore `Cargo.toml`, which v2.0.3 shipped empty. An in-place edit
  truncated the file before reading it, and the tag was pushed without a build
  in between. **Do not use v2.0.3** — its manifest does not parse, so cargo
  cannot resolve it at all; v2.0.4 is v2.0.3 with the manifest intact and
  nothing else changed. The tag is left in place rather than moved, because a
  published tag that something may already have fetched should not change
  meaning underneath it.

## [v2.0.3] — 2026-08-23

**Broken — do not use.** Shipped with an empty `Cargo.toml`; superseded by
v2.0.4, which is identical apart from the restored manifest.

### Added
- **test:** `fsck_reports_a_journal_the_superblock_only_claims_to_have` —
  v2.0.2 added the `journal-advertised-but-absent` check but nothing proved it
  fires. The test builds a 64 MiB filesystem that really does have a journal,
  takes the journal inode away while leaving `has_journal` set — re-encoding
  the superblock so its checksum stays valid and nothing but this check can
  notice — and requires `fsck` to name it at pass 0, `Serious`. A check with
  no test is the same position the defect was found in.

## [v2.0.2] — 2026-08-23

### Fixed
- **fix:** a filesystem below the journal size class's floor advertised a
  journal it did not have (#3). `has_journal` comes from the profile and the
  journal's *size* from `default_journal_blocks`, which returns nothing below
  2048 blocks — and the guard only ran one way: no feature meant no journal,
  but no journal did not clear the feature. The result was a superblock with
  `has_journal` set, zero journal blocks and `s_journal_inum` unset. `mke2fs`
  never emits that shape and a kernel will not mount it: it looks the journal
  inode up, finds nothing and refuses. It landed on filesystems of 1–7 MiB at
  4 KiB blocks, which is where config, secret and log volumes live and where
  it was least likely to be noticed. `Geometry::compute` now clears the
  feature once the block count is known, and re-runs `normalise` rather than
  clearing the dependent features by hand — so the orphan file goes with it,
  since replaying one is a journal's job. On a 1 MiB filesystem that orphan
  file was 128 KiB, an eighth of the whole thing.
- **fix:** `fsck` passed those filesystems. Every pass ran and found nothing,
  which is why the defect survived: a writer's output verified only by its own
  reader proves nothing. Pass 0 now reports `journal-advertised-but-absent`
  when the superblock sets `has_journal` and names no journal inode.

### Added
- **test:** `tests/journal_floor.rs` — every size from 1 to 7 MiB claims no
  journal, 8 MiB and up still get one, the orphan file follows the journal,
  and an explicitly sized `JournalSize::Blocks` is not second-guessed by the
  size class.

### Note
- **Output changes for filesystems under 8 MiB at 4 KiB blocks.** They are
  smaller and now mountable. Nothing above that floor changes.

## [v2.0.1] — 2026-08-20

### Fixed
- **fix:** `no_std` builds could not link at all: `crc32c` detects SSE4.2 at
  runtime and so requires `std`, and `f64::floor` is not in `core`. `crc32c` is
  now optional behind `std`, with a software `crc32c_sw` for firmware —
  checksumming a superblock and a few inodes, not gigabytes — and the reserved
  block count truncates by cast, which is the same value for a non-negative
  number and what `mke2fs` computes anyway.
- **fix:** The software crc32c initially omitted the inversion at both ends that
  `crc32c::crc32c_append` performs, so it produced different values — a
  filesystem written on a host would have disagreed with firmware about every
  checksum it carries. Caught by the agreement test rather than in the field.

### Added
- **test:** `csum::sw_tests` asserts the software and accelerated crc32c agree
  across five inputs and three seeds. This is the test that found the inversion
  bug above, and it is the reason to have written it.

## [v2.0.0] — 2026-08-19

### Breaking
- **BREAKING:** `std` is now a default feature. A consumer using
  `default-features = false` previously still got the whole crate; it now gets
  only the `no_std` core, and must ask for `features = ["std"]` to keep the
  formatter, checker and device layer. **Consumers using default features are
  unaffected** — `std` is on, every module is present, and the API is unchanged.

### Added
- **feat:** `read` — a synchronous, `no_std`, read-only path. `BlockReader` is
  the seam (`fn read_at(&self, offset, buf)`), and `Ext4` mounts a filesystem,
  resolves a path, walks an inode's extent tree and reads a file. No writing,
  no allocation policy, no journal replay.

  This exists because the consumer that needs an ext4 reader most cannot have a
  runtime: **a UEFI driver reads a kernel out of a filesystem before the kernel
  exists.** Writing a second reader for firmware would mean two hand-maintained
  implementations of one on-disk format, drifting, where the failure mode is
  *the node does not boot*. So the format has one definition and two ways to
  reach it — the async `fs` for hosts, `read` for firmware, both over the same
  `structs`.
- **feat:** `Error::DeviceRead { offset }` — what the `no_std` path returns when
  a read fails. `Error::Io` wraps `std::io::Error` and so is `std` only;
  firmware has no `io::Error` to wrap.
- **test:** Four round-trip tests read back filesystems *this crate formatted*,
  at 1 KiB and 4 KiB blocks — superblock geometry, the root directory's `.` and
  `..`, path resolution, and refusing a zeroed device. If the formatter and the
  reader ever disagree about the layout, that is where it surfaces.

### Changed
- `tokio`, `async-trait`, `futures`, `uuid` and `tracing` are now optional,
  enabled by `std`. `thiserror`, `crc32c` and `bitflags` build with
  `default-features = false`.
- `compare`, `device`, `format`, `fs`, `fsck` and `mmp` are gated on `std` —
  they are the async I/O layer. `bytes`, `csum`, `features`, `journal`,
  `layout`, `params` and `structs` were already synchronous and need nothing.
- `Superblock::uuid_string` is `std` only; it needs the `uuid` crate. A `no_std`
  consumer has `sb.uuid` as raw bytes, which is what firmware wants anyway.

## [v1.4.0] — 2026-08-18

### Added
- **feat:** `fsck` verifies the checksum on every extent-tree node that lives
  in a block of its own, and `Filesystem::bad_extent_checksums` exposes the
  same check. This is the check whose absence let v1.3.1's bug through: walking
  an extent tree reads the entries and never looks at the four bytes after
  them, so a tail written where no other reader looks passed our own `fsck`
  while `e2fsck` reported "extent block passes checks, but checksum does not
  match extent" and the kernel refused the file with EIO. A new test corrupts
  a leaf's tail, leaving every entry intact, and asserts the check reports it —
  a filesystem that only fails on a foreign reader is one we could not see
  before. Relates to #1 and fio.ext4.rs#2.

## [v1.3.1] — 2026-08-18

### Fixed
- **fix:** The journal's extent leaf writes its checksum at
  `EXT4_EXTENT_TAIL_OFFSET` — `sizeof(header) + sizeof(extent) * eh_max`, where
  the kernel and `e2fsck` read it and the last byte they checksum — instead of
  at the end of the block. The two coincide only when the room after the header
  divides into entries with exactly four bytes spare: true at 1 KiB and 4 KiB
  blocks, false at 2 KiB, 8 KiB and 32 KiB, where the checksum landed four
  bytes past where any other reader looks. On such a filesystem a journal
  needing more than the four extents an inode holds got a leaf no foreign
  reader would accept — reachable at 2 KiB, which `mke2fs` picks by size class.
  Our own reader derived the offset the same wrong way, so `fsck::check` stayed
  clean and only a real `e2fsck` objected. `extent::tail_offset` now names the
  offset once, and the journal-extent test runs at 1 KiB, 2 KiB and 4 KiB —
  without the fix only the 2 KiB case fails. Closes #1.

## [v1.3.0] — 2026-08-18

### Added
- **feat:** `Params::zeroed_medium` — say that the device already reads back as
  zeros, and the inode tables and journal body are not written, because they
  are already what they must be. The image is **byte-identical** either way,
  which a test asserts across ext2/3/4; the difference is only in how much was
  written to produce it. On a 1 TiB volume: 17.15 GiB and 4m 11s becomes
  151.8 MiB and 2s. True of a fresh sparse file, an untouched thin volume, or a
  device just discarded — and of nothing else. Also `--zeroed-medium` on the
  CLI.
- **test:** `tests/sector_size.rs` — the block size we choose for each
  combination of the two sector sizes real drives report (512 and 4096) and a
  range of capacities, asserted against values measured from `mke2fs` 1.47.3 on
  real loop devices. The row that matters is a small volume on 4 KiB sectors:
  its size class asks for 1024-byte blocks and the sector size overrules it,
  which is the case that produced a mountable, unwritable filesystem in
  stormblock#39. `verify-on-linux.sh` now re-derives the table from a real
  `mke2fs` on every run, so it cannot go stale unnoticed.

### Fixed
- **fix:** `examples/writemap` credited a group's bitmaps and inode table to
  whichever group the blocks physically sit in. With `flex_bg` they sit in the
  flex group's leader, so only the leader's were recognised and every other
  group's landed in the catch-all row: inode tables read 1,024 MiB when they
  were 16,384, and 62 MiB of bitmaps hid in "journal, root, lost+found,
  other". The map is now built from every group's own descriptors, and the
  leftover is two runs — the journal, and root plus `lost+found` in group 0.
  The totals were never wrong, so the measurement in the entry below stands.
- **fix:** `read_block_bitmap` and `read_inode_bitmap` returned the block on
  disk even for a group flagged `BLOCK_UNINIT` or `INODE_UNINIT`, where
  nothing was ever written to it — the flag says to compute the bitmap from
  the geometry, and the descriptor checksum vouches for the flag. Once the
  formatter stopped writing those bitmaps, our own `fsck` read them and
  reported every uninitialised group as differing from the inodes in use. On a
  fresh device the two agree by accident, because unwritten reads back as
  zeros and an all-free bitmap is zeros; `a_dirty_medium_formats_just_as_clean`
  formats onto a device filled with `0xff` first, so the difference between
  "wrote zeros" and "wrote nothing" is visible to a test at all.
- **fix:** a journal larger than the four extents an inode holds — anything
  above about 56 GiB — moved its extents to an extent tree block of their own,
  and that block was written with neither the checksum tail `metadata_csum`
  requires nor a `max` that left room for one. The filesystem was correct
  everywhere else and its journal could not be read at all: `e2fsck` reported
  "Superblock has an invalid journal (inode 8)" and refused to check further.
  Every fixture and every verification case stopped below 56 GiB, so nothing
  reached the path. Now checked from 56 GiB to 1 TiB, and covered by a test
  that asserts the leaf's checksum directly.
- **fix(docs):** the deck's table headers were invisible on dark slides. The
  file carries no doctype, so a browser opening it from disk renders it in
  quirks mode, where a table does not inherit colour from its ancestors — the
  header fell back to black on a black slide. Colour is now stated on `th` and
  `td` instead of inherited, and the copy in this repository is a complete
  document rather than a fragment. Every slide is checked for overflow at four
  aspect ratios.

### Changed
- **perf:** two writes that no reader reads and that `mke2fs` does not make.
  Reserved GDT blocks in a backup group are reserved space and nothing more —
  only group 0's are the resize inode's indirect blocks, listing every backup
  copy — so only group 0's are written. And a group whose descriptor carries
  `BLOCK_UNINIT` or `INODE_UNINIT` has no authoritative bitmap on disk: the
  flag says to compute it from the geometry, and the descriptor checksum
  vouches for the flag. The bitmaps are still built, because their checksums
  go in the descriptor either way; they are simply not written. On a 1 TiB
  ext4 with 8,192 groups: **17,563.7 MiB in 35,463 writes becomes 17,429.8 MiB
  in 19,547** — 133.9 MiB and 45% of the write calls, of which 72 MiB is the
  reserved GDT alone (80.0 MiB down to 8.0). Measured with
  `examples/writemap`, before and after, rather than reasoned about.

### Documentation
- **docs:** `examples/writemap.rs` — a device that stores nothing and records
  every write, so a 1 TiB format costs no disk and still says exactly which
  bytes it would have touched, classified block by block into what lives
  there. A single write can span a whole flex group's worth of bitmaps, and
  attributing all of it to the first block's kind is how a measurement lies to
  you, so it does not.
- **docs:** `examples/fsckgolden.rs` — runs our `fsck` over the recorded
  real-`mke2fs` images, so "our checker is happy with their filesystems" is a
  command rather than a claim.
- **docs:** `examples/replay.rs` — diffs a directory of raw images against the
  golden `mke2fs` references, so the deck's claim about what the compare tool
  first reported is a command that can be run rather than a recollection.
  Replayed against the formatter as it stood at `6beafd3`, immediately before
  those differences were fixed: 33 structural differences over the six
  references, in four kinds — `bg_flags` missing `INODE_ZEROED` (16), `bg_flags`
  missing `BLOCK_UNINIT` (8), `s_lpf_ino` recorded rather than left zero (6),
  and the resize inode's block map, which *is* the reserved GDT blocks (3).
- **docs:** removed a wrong figure from the deck. It claimed a 1 TiB filesystem
  formats in 7 seconds and allocates 353 MiB. Measured: **4m 11s and 17.15 GiB**
  by default, or 26s and 1.15 GiB with `lazy_itable_init`. Real `mke2fs` on the
  same geometry: under a second and 18 MiB. The gap is the inode table — 16 GiB
  of zeros we write and `mke2fs` does not, plus a 1 GiB journal body it also
  leaves unwritten. See the open issue on defaults.
- **docs:** the deck's subject is now the method rather than the filesystem —
  *Writing a Rust Library with AI*, with ext4 as the worked example. Four new
  slides: the five moves in order; what the assistant was good at and what it
  never once did; the phrasings that focused it, against the ones that did not;
  and how the method transfers to protocols, codecs and parsers — including
  what to do when there is no reference implementation to diff against.
- **docs:** corrected how this crate describes its own provenance, in the
  README, `CLAUDE.md` and the deck. It was written **from the ext4
  specification**, then held to real `mke2fs` output by the comparison tool,
  with the e2fsprogs source consulted at the specific fields where the two
  disagreed — to establish *why* a difference is there. Saying it was "derived
  from the e2fsprogs source" described neither the method nor the provenance
  accurately.
- **docs:** the deck now names the culprit instead of describing the mechanism
  around it. The analysis loop is drawn as a cartoon strip — six panels, the
  time between them, and the assistant's own confident wrong answers in full,
  including twice blaming MikroTik for a correctly-behaving implementation.
  Three new slides trace the actual fault: a hand-rolled formatter whose
  feature list was chosen by whether the symptom moved, and then, after it was
  replaced, a `logical_sector_size()` left to its 512-byte default by a thin
  volume that is not a real block device and had to report it.
- **docs:** `docs/presentation/thumbnail.html` and two rendered thumbnails.
- **docs:** `docs/presentation/ext4-rust.html` — a deck on how the two crates
  were built: the analysis loop that spent three days on the wrong code, the
  definition and the single rule that broke it, the features, and the seven
  kinds of verification with what each one caught that the others missed.

## [v1.2.0] — 2026-08-14

### Added
- **`structs::htree`** — the `dir_index` on-disk format: the directory hash
  (legacy, half-MD4 and TEA, in both the signed and unsigned conventions), the
  root and interior node layouts, and the index block checksum. Hash values are
  asserted against `debugfs -R "dx_hash ..."` from e2fsprogs 1.47.3 rather than
  against this implementation, because a wrong hash builds a filesystem that is
  structurally perfect and still broken.
- `Filesystem::lookup` walks a directory's hash index when it has one,
  answering in a two- or three-block walk instead of a read of the whole
  directory. Runs of names that share a hash are followed across leaves.
- `Superblock::has_dir_index` and `Superblock::has_filetype`.

### Fixed
- `htree::set_entry` no longer writes the first entry's hash. Those four bytes
  are the index's count and limit — `struct ext2_dx_countlimit` and the first
  `struct ext2_dx_entry` deliberately share an address. Writing a hash there set
  the limit to zero, which put the checksum tail on top of the first entry's
  block pointer: a tree that passed every structural check and pointed at
  nothing.

## [v1.1.0] — 2026-08-13

### Added
- **Extended attribute codecs** — `structs::xattr`, covering both places
  ext4 keeps them: in the spare room after the inode's fixed fields, and in a
  block of their own when they do not fit. Handles the name-prefix indices
  (`user.`, `security.`, `system.`, `trusted.`), the entry hash that block
  storage requires, and the block's checksum. This is what lets a filesystem
  carry SELinux labels and POSIX ACLs, and so what lets a container image or
  an unpacked tarball work rather than merely exist.

## [v1.0.2] — 2026-08-12

### Fixed

- **`FileDevice` now asks the kernel for the device's logical sector size**
  instead of assuming 512. v1.0.1 added the sector-size *mechanism* but no
  detection, so on a real 4 KiB-sector device it still produced a 1 KiB-block
  filesystem unless the caller passed `--sector-size` — which is not a fix.
  Measured on a 4 KiB loop device: ours now chooses 4096 with no flag, matching
  `mke2fs`; on a 512-byte device both still choose 1024.

### Added

- Three ways to state a sector size, for storage that cannot be probed:
  override `BlockDevice::logical_sector_size()`, pass `Params::sector_size`,
  or use `--sector-size`. `Params` wins over the device. Documented in the
  crate docs and README, since a consumer implementing `BlockDevice` over its
  own volumes is exactly who needs it.

## [v1.0.1] — 2026-08-12

### Changed

- **Licence is now `MIT OR Apache-2.0`**, the Rust ecosystem's usual pair,
  replacing GPL-2.0-or-later. The MIT arm is GPLv2-compatible, so nothing here
  constrains a kernel or RHEL consumer.

## [v1.0.0] — 2026-08-12

First stable release. The public API is settled and the full semver contract
applies from here: a breaking change needs a major bump.

**What 1.0 claims.** The formatter produces filesystems with *zero structural
differences* from real `mke2fs` 1.47.3 across seven golden references — ext2,
ext3 and ext4, at 1 KiB and 4 KiB blocks, with and without a journal, on
512-byte and 4 KiB-sector devices. Every configuration is mounted and written
by a real Linux kernel before release. Feature parity with `mke2fs` is exact:
the known-gaps list in the parity test is empty.

**What 1.0 does not claim.** Feature completeness. `meta_bg` is written but only
reachable past ~200 TiB; triple indirection is read but not written; journal
*replay* is absent: 1.0 creates journals but does not replay them. None of those require an
API change to add.

### Added

- **Async, parallel formatter.** `BlockDevice` takes `&self` for reads *and*
  writes, so one format fans out across block groups and many formats run at
  once. File, raw-device and in-memory implementations; a consumer can plug in
  storage that is not a block device at all.
- **ext2, ext3 and ext4** from one code path, with `mke2fs.conf` size-class
  defaults, profiles and `-O` feature parsing.
- **Byte-exact on-disk structures** — superblock, group descriptors, inode,
  directory entries, extents, JBD2 — with offsets asserted against `ext2_fs.h`
  rather than assumed. No `unsafe` in the library.
- **Geometry** matching `mke2fs`: block and inode sizing, `sparse_super`
  backups, reserved GDT blocks, `flex_bg` table placement allocated around
  superblock backups, and `meta_bg` distribution past ~200 TiB. Group placement
  is computed, never materialised — 64 TiB yields 524 288 groups and any one of
  them is O(1) to place.
- **Journal** creation: JBD2 superblock, `mke2fs` sizing, fragmented allocation
  where no contiguous run exists, and the `s_jnl_blocks` inode backup.
- **`orphan_file`**, `resize_inode`, `64bit`, `huge_file`, `dir_nlink`,
  `extra_isize`, `metadata_csum` and `metadata_csum_seed`.
- **`fsck`** — the six e2fsck passes, check and repair. Checking never writes;
  repair writes only what a pass proved wrong and records every change.
  `e2fsck`-compatible exit codes.
- **`compare`** — a field-by-field structural diff between two filesystems,
  classing each difference as identity, incidental or structural so a real
  divergence is not lost among the UUIDs and timestamps that always differ.
- **`mmp`** — multiple mount protection: the race-and-wait fence that stops two
  hosts mounting one shared volume read-write. A refusal names the holder.
- **`mkfs-ext4` and `fsck-ext4` binaries** with `mke2fs`- and `e2fsck`-compatible
  flags and exit codes. Install them as `mkfs.ext4` and `fsck.ext4`.

### Fixed

Every one of these was found by diffing against real `mke2fs`, by `e2fsck`, or
by a kernel mount — not by inspection:

- **crc32c convention.** `ext2fs_crc32c_le` is the bare table update with no
  complement at either end; the `crc32c` crate's `crc32c_append` complements on
  both. Every metadata checksum was wrong and e2fsck rejected the superblock.
- **Journal checksums** are not written at format time, even with
  `metadata_csum`. Setting `csum_v3` produced "Journal superblock is corrupt".
- **Reserved GDT blocks** are the resize inode's indirect blocks, listing their
  own backup locations — not padding to be zeroed.
- **`flex_bg` placement** allocates around superblock backups rather than laying
  metadata out as one contiguous run, which overlapped group 1's backup at
  256 MiB.
- **`meta_bg`**: a group can hold a descriptor block copy and no superblock
  backup, so the placement guard must not test `has_super` first.
- **`BLOCK_UNINIT`, `INODE_ZEROED` and `s_lpf_ino`** now match what `mke2fs`
  writes.
- **Journal placement** follows `get_midpoint_journal_block()` — the emptiest
  group beside the midpoint, not the midpoint — and a block-mapped journal
  interleaves its indirect blocks with its data.
- **The device's logical sector size sets the floor for the block size.** The
  same 256 MiB filesystem gets 1 KiB blocks on a 512-byte-sector device and
  4 KiB blocks on a 4 KiB one. A filesystem whose blocks are smaller than the
  device's sector cannot be written a block at a time.
- **Special files**: an inode's `i_block` is not always a block map. For a
  device it holds the device number and for a fast symlink the target path;
  walking those as block pointers reads a major/minor pair as a physical block.

### Verified

- `tests/golden_compare.rs` — zero structural differences from real `mke2fs`
  across seven reference filesystems, diffing the images themselves rather than
  their `dumpe2fs` text.
- `tests/verify-on-linux.sh` — eleven configurations put through
  `e2fsck -fn` → loop mount → write → unmount → `e2fsck -fn` on Fedora 43,
  Linux 6.17; plus five named corruptions repaired by our checker and accepted
  by e2fsprogs.
- A 1 TiB filesystem, where `meta_bg` triggers on its own, formats in 7 seconds
  using 353 MiB of actual allocation, mounts showing 957 GiB free, and checks
  clean.
- The kernel takes our MMP fence: the sequence moves off `SEQ_CLEAN` and it sets
  its own check interval.

### Development history

The entries below record how the above was reached, newest last.

### 2026-08-12
- **docs:** Add `mmp` (multiple mount protection) to the work plan. On shared
  block storage — which is exactly what stormblock exports — two hosts can be
  handed the same device, and ext4 has no way to notice. MMP is the only
  multi-host primitive the on-disk format has, and it exists to prevent
  concurrent read-write mounts rather than to arbitrate them.
- **feat:** Scaffold the `mkfs-ext4` crate — async, parallel ext2/ext3/ext4
  formatter and checker, written from the e2fsprogs source as reference rather
  than derived from any existing in-tree formatter.
- **docs:** Record the work plan, licensing posture (GPL-2.0-or-later, matching
  e2fsprogs) and the reason this is a from-scratch build in `CLAUDE.md`.
- **test:** Vendor six deterministic golden filesystems generated by real
  `mke2fs` 1.47.3 on dev.g8.lo (ext2/ext3/ext4, 1 KiB and 4 KiB blocks, with
  and without a journal), plus their `dumpe2fs` output. Pinning `-U`,
  `-E hash_seed` and `SOURCE_DATE_EPOCH` makes `mke2fs` byte-reproducible,
  which turns "match the reference" into an exact test rather than a judgement.
- **feat:** Add `params` (mke2fs profiles, size-class defaults, feature
  resolution) and `layout` (block/inode geometry, sparse_super backups,
  reserved GDT blocks, flex_bg table placement). Group placement is computed on
  demand rather than materialised, so a 64 TiB filesystem with 524 288 groups
  costs nothing to describe.
- **test:** Geometry and feature masks are asserted against all six golden
  `mke2fs` references, plus every size class from floppy to 128 TiB, the 16 TiB
  `64bit` boundary and the `meta_bg` limit.
- **feat:** Add `journal` (JBD2 superblock, mke2fs journal sizing) and `format`
  (the parallel async formatter). ext2, ext3 and ext4 images now pass real
  `e2fsck -fn`, mount read-write under a Linux 6.17 kernel, accept writes, and
  stay clean after unmount — verified for 16 MiB to 1 GiB at 1 KiB and 4 KiB
  blocks by `tests/verify-on-linux.sh`.
- **fix:** `csum::crc32c` now matches `ext2fs_crc32c_le`, which is the bare
  table update with no complement at either end. The `crc32c` crate's
  `crc32c_append` complements on entry and exit, so every metadata checksum was
  wrong and e2fsck rejected the superblock outright.
- **fix:** Write no journal features and no journal checksum at format time.
  `mke2fs` leaves "Journal features: (none)" even on a `metadata_csum`
  filesystem; setting `csum_v3` made e2fsck report "Journal superblock is
  corrupt".
- **fix:** Reserved GDT blocks are the resize inode's indirect blocks, each
  listing where its own backup copies live — not padding to be zeroed.
  Zeroing them left e2fsck with "Resize inode not valid".
- **fix:** Place flex_bg bitmaps and inode tables by allocation rather than
  arithmetic, stepping over superblock backups and descriptor tables in the
  way. A contiguous run overlapped group 1's backup superblock on a 256 MiB
  filesystem and e2fsck rejected the descriptors.
- **feat:** Record `s_jnl_blocks` and `s_jnl_backup_type`, the journal inode
  backup `mke2fs` writes ("Journal backup: inode blocks").
- **perf:** Build block bitmaps by marking ranges instead of querying placement
  once per block. The unit suite went from 7.7s back to 0.05s; the per-block
  form would have dominated the cost of formatting anything large.
- **feat:** Add `fs` — an opened filesystem: superblock and group descriptor
  decoding, inode lookup, logical-to-physical resolution through extent trees
  and indirect blocks, directory walking, path resolution, and opening from a
  superblock backup. Shared by `fsck` and the forthcoming `fio.ext4.rs`.
- **feat:** Add `fsck` — the six e2fsck passes, check and repair. Detects and
  corrects wrong free counts, wrong bitmaps, wrong link counts, bad checksums,
  duplicate block claims, malformed directories and disconnected trees.
  Checking never writes; repair records every change and re-checks clean.
- **fix:** Allocate the journal in as many runs as the free space allows. A
  filesystem without `flex_bg` opens every group with its own metadata, so the
  longest contiguous run is shorter than a group — an 8192-block journal on a
  256 MiB ext3 filesystem had nowhere to go and the format failed outright.
  Extent-mapped journals gain a leaf block when more than four extents are
  needed.
- **feat:** `BlockDevice` is now implemented for `&D`, so a device can be
  formatted and then checked without giving up ownership.
- **feat:** Add the `mkfs-ext4` and `fsck-ext4` binaries, with `mke2fs`- and
  `e2fsck`-compatible flags and exit codes. Install them as `mkfs.ext4` and
  `fsck.ext4` — Rust will not accept a `.` in a crate name, and those are the
  names `mkfs -t ext4` and `fsck -t ext4` dispatch on.
- **test:** `verify-on-linux.sh` now judges our repairs by real `e2fsck`. Five
  named corruptions are introduced, repaired with our fsck, and handed to
  e2fsprogs for a verdict; all five are accepted. A checker whose repairs the
  reference implementation rejects is worse than no checker.
- **fix:** A plain `cargo build` failed: the default feature declared two
  binaries that did not exist.
- **feat:** Implement `meta_bg`. Past the point where a contiguous descriptor
  table would take three quarters of a block group, the table is distributed:
  one descriptor block per meta block group, kept in that group's first, second
  and last group, and the resize inode is dropped. Geometry turns it on the way
  `mke2fs` does, and `-O meta_bg` forces it at any size.
  Verified at scale: a 1 TiB filesystem formats in 7 seconds, occupies 353 MiB
  on a sparse file, passes `e2fsck -fn`, mounts, takes writes, and checks clean
  again.
- **fix:** A group can hold a descriptor block copy and no superblock backup —
  under meta_bg the last group of a meta block group does exactly that. Both
  the bitmap builder and `in_super_region` tested `has_super` first and so left
  that block marked free; e2fsck reported thousands of block bitmap
  differences. `super_overhead` already accounts for both, so the guard was
  simply wrong.
- **feat:** Implement `orphan_file`, closing the last feature gap against real
  `mke2fs`. The ext4 profile now creates an orphan-tracking file at inode 12,
  sized as `ext2fs_default_orphan_file_blocks()` computes, each block carrying
  the `EXT4_ORPHAN_BLOCK_MAGIC` tail and a checksum bound to the inode, its
  generation and the block number. Silently dropped when there is no journal,
  as `mke2fs` does — the orphan list exists for a journal to replay.
  `tests/golden_geometry.rs` no longer needs a known-gaps list.
- **fix:** fsck no longer reports the orphan file as an unreferenced inode. It
  sits outside the directory tree by design, reachable only through
  `s_orphan_file_inum`, so having no name is its normal state.
- **feat:** Add `compare` — a structural diff between two filesystems, field by
  field, with differences classed as identity, incidental or structural so a
  real divergence is not lost among expected ones. Features are named rather
  than printed as hexadecimal masks.
- **test:** `tests/golden_compare.rs` diffs our output against the golden
  `mke2fs` images themselves, not just their `dumpe2fs` text. **Zero structural
  differences** across all six references.
- **fix:** Four divergences from `mke2fs` that the compare module found on its
  first run:
  - `s_lpf_ino` is left zero; `mke2fs` never sets it.
  - `INODE_ZEROED` is set whenever the inode table was written, checksums or
    not — which is why a plain ext2 filesystem carries it and nothing else.
  - `BLOCK_UNINIT` is set on checksummed filesystems for any group with no
    blocks in use, except the last, whose bitmap carries padding.
  - The journal goes where `get_midpoint_journal_block()` puts it: the emptiest
    of the groups either side of the midpoint, not the midpoint itself. On a
    64 MiB ext4 filesystem that is block 16385, not 30720.
- **fix:** A block-mapped journal is allocated block by block with its indirect
  blocks interleaved, as `mke2fs` does, rather than all data first and the
  indirect blocks after. Same file, and each indirect block now sits beside the
  data it describes.
- **feat:** Implement `mmp` — multiple mount protection. Shared block storage
  can hand one device to two hosts and ext4 has no other way to notice; MMP is
  the only multi-host primitive the format has, and it fences rather than
  arbitrates. Format-time allocates `s_mmp_block` and writes the structure
  clean; `-O mmp` and `--mmp-update-interval` control it. Open-time implements
  the race-and-wait of `ext2fs_mmp_start()`: stamp a sequence, wait out two
  check intervals, refuse if it moved. A refusal names the holder from
  `mmp_nodename` rather than leaving an operator to guess.
  A dead holder can be taken over; a running check and an unknown sequence are
  refused distinctly.
  Verified with a real kernel: it mounts our MMP filesystem and **takes the
  fence** — the sequence moves from `SEQ_CLEAN` to its own and it sets its own
  check interval.
- **fix:** fsck now claims the MMP block. It belongs to no inode and no group's
  metadata, so nothing else would ever account for it.
- **feat:** `Inode` learned about special files: `has_block_map()` tells a
  caller when `i_block` holds something other than block pointers, and
  `device_numbers()` / `set_device_numbers()` encode a device the way the
  kernel reads it — the classic 16-bit slot for small numbers, the wider
  encoding beyond. Without this a checker walks a device's major and minor
  number as if it were a physical block.
- **fix:** The device's logical sector size now sets the floor for the block
  size, as `mke2fs` does. This changes the answer: the same 256 MiB filesystem
  gets **1 KiB blocks on a 512-byte-sector device and 4 KiB blocks on a 4 KiB
  one**, because the size-class default is raised to the sector size. A
  filesystem with blocks smaller than the device's sector cannot be written a
  block at a time, and an implementation is entitled to refuse it — which makes
  this a candidate cause of stormblock#39, where a 256 MiB template was
  exported over a volume reporting 4096-byte sectors.
  `BlockDevice::logical_sector_size()` reports it, `Params::sector_size` and
  `--sector-size` override it, and an explicit block size below the sector is
  refused with a message rather than accepted.
- **test:** An eighth golden reference generated on a 4 KiB-sector loop device.
  Zero structural differences there too.
