//! Laying the filesystem down.
//!
//! Mirrors what `mke2fs` writes, in the order it matters: geometry, then the
//! metadata each block group owns, then the root directory and `lost+found`,
//! then the superblock and its backups.
//!
//! Block groups are disjoint byte ranges, so they are written concurrently
//! rather than one after another — the reason [`BlockDevice`] takes `&self`.
//!
//! Nothing is held per group for the length of a format. Each group's bitmaps
//! are built, written and dropped, and the descriptor table is built and
//! written a bounded chunk of descriptor blocks at a time, so memory is set by
//! the concurrency and the chunk size, not by the filesystem's size.

#[cfg(not(feature = "std"))]
use alloc::{string::String, string::ToString, vec::Vec};

use futures::stream::{FuturesUnordered, StreamExt};

use crate::bytes::put_u32;
use crate::csum::{self, GroupDescCsum};
use crate::device::BlockDevice;
use crate::error::{Error, Result};
use crate::features::{CompatFeatures, IncompatFeatures, RoCompatFeatures};
use crate::journal::{self, JournalSuperblock};
use crate::layout::Geometry;
use crate::params::{E2fsprogs, JournalSize, Params};
use crate::structs::dirent::{self, file_type, DirEntry};
use crate::structs::extent::{self, Extent};
use crate::structs::group_desc::{bg_flags, GroupDesc};
use crate::structs::inode::{iflags, mode, Inode};
use crate::structs::superblock::{self, ino, Superblock, SUPERBLOCK_LEN, SUPERBLOCK_OFFSET};

/// What a format produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// Total blocks.
    pub blocks_count: u64,
    /// Block size in bytes.
    pub block_size: u32,
    /// Total inodes.
    pub inodes_count: u32,
    /// Blocks not used by metadata, the root directory or the journal.
    pub free_blocks_count: u64,
    /// Inodes still available.
    pub free_inodes_count: u32,
    /// Block groups.
    pub group_count: u32,
    /// Filesystem UUID.
    pub uuid: [u8; 16],
    /// Volume label.
    pub label: String,
    /// Journal blocks, or zero when there is no journal.
    pub journal_blocks: u32,
}

impl Report {
    /// The UUID in canonical hyphenated form.
    pub fn uuid_string(&self) -> String {
        uuid::Uuid::from_bytes(self.uuid).hyphenated().to_string()
    }
}

/// A run of blocks set aside for something other than group metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    start: u64,
    len: u64,
}

/// Everything decided before a byte is written.
struct Plan {
    geom: Geometry,
    uuid: [u8; 16],
    hash_seed: [u32; 4],
    mkfs_time: u64,
    label: String,
    /// Non-metadata allocations: root directory, `lost+found`, the resize
    /// inode's indirect block and the journal.
    runs: Vec<Run>,
    root_block: u64,
    lost_found_start: u64,
    lost_found_blocks: u32,
    resize_dind: Option<u64>,
    journal_start: Option<u64>,
    /// Journal blocks, the fast-commit area included.
    journal_blocks: u32,
    /// Of those, the fast-commit area at the end (`s_num_fc_blks`).
    journal_fc_blocks: u32,
    /// The journal's blocks, which need not be one contiguous run.
    journal_runs: Vec<Run>,
    /// Extents mapping the journal on a filesystem with extents.
    journal_extents: Vec<Extent>,
    /// Block holding the journal's extent leaf, when more extents are needed
    /// than the four that fit inside the inode.
    journal_extent_leaf: Option<u64>,
    /// Indirect blocks mapping the journal on a filesystem without extents.
    journal_indirect: IndirectMap,
    /// The journal inode's `i_block` image, backed up into `s_jnl_blocks`.
    journal_i_block: [u8; crate::structs::inode::I_BLOCK_LEN],
    /// Inode holding the orphan file, when the feature is on.
    orphan_inode: Option<u32>,
    /// The orphan file's blocks.
    orphan_runs: Vec<Run>,
    /// The orphan inode's `i_block` image.
    orphan_i_block: [u8; crate::structs::inode::I_BLOCK_LEN],
    /// Extent leaf for the orphan file, if it needed one.
    orphan_extent_leaf: Option<u64>,
    /// Indirect blocks mapping the orphan file without extents.
    orphan_indirect: IndirectMap,
    /// Block holding the multiple-mount-protection structure.
    mmp_block: Option<u64>,
    /// Seconds a holder promises to heartbeat within.
    mmp_update_interval: u16,
    csum_scheme: GroupDescCsum,
    csum_seed: u32,
    lazy_itable: bool,
    zeroed_medium: bool,
    resuid: u16,
    resgid: u16,
    /// `Params::concurrency`: how many groups are in flight at once.
    concurrency: Option<usize>,
    /// `s_overhead_clusters`.
    overhead_clusters: u32,
}

impl Plan {
    /// `s_jnl_blocks` — a copy of the journal inode's block map and size.
    ///
    /// Fifteen words of `i_block`, then the high and low halves of the size.
    /// If the journal inode is ever lost, this is what lets e2fsck find the
    /// journal again, which is why `dumpe2fs` reports "Journal backup: inode
    /// blocks" on any journalled filesystem.
    fn jnl_blocks_backup(&self) -> [u32; 17] {
        let mut out = [0u32; 17];
        if self.journal_blocks == 0 {
            return out;
        }
        for (i, slot) in out.iter_mut().take(15).enumerate() {
            *slot = crate::bytes::get_u32(&self.journal_i_block, i * 4);
        }
        let size = self.journal_blocks as u64 * self.geom.block_size as u64;
        out[15] = (size >> 32) as u32;
        out[16] = size as u32;
        out
    }
}

/// A simple forward-scanning allocator over the blocks metadata left alone.
///
/// Holds the few numbers it needs rather than a reference to the geometry, so
/// the geometry can move into the [`Plan`] afterwards.
struct Allocator<F: Fn(u64) -> bool> {
    blocks_count: u64,
    first_data_block: u64,
    block_size: u32,
    /// Blocks per cluster, as a power of two: 0 without bigalloc (#12).
    cluster_bits: u32,
    runs: Vec<Run>,
    metadata: F,
}

impl<F: Fn(u64) -> bool> Allocator<F> {
    /// Whether the cluster holding `block` is in use: some block of it holds
    /// metadata or has been allocated. Under bigalloc a cluster is the unit
    /// of allocation, so a file never shares one with anything else; without
    /// it a cluster is the block.
    fn taken(&self, block: u64) -> bool {
        let first = self.cluster_start(block);
        let end = (first + (1 << self.cluster_bits)).min(self.blocks_count);
        self.runs.iter().any(|r| r.start < end && first < r.start + r.len)
            || (first..end).any(|b| (self.metadata)(b))
    }

    fn cluster_start(&self, block: u64) -> u64 {
        block & !((1u64 << self.cluster_bits) - 1)
    }

    /// The first block of the cluster after the one holding `block`.
    fn next_cluster(&self, block: u64) -> u64 {
        self.cluster_start(block) + (1 << self.cluster_bits)
    }

    /// Allocate `count` free blocks at or after `goal`, in as few runs as the
    /// free space allows.
    ///
    /// A large file need not be contiguous, and on a filesystem without
    /// `flex_bg` it usually cannot be: every group opens with its own
    /// superblock copy, bitmaps and inode table, so the longest free run is
    /// always shorter than a group. An 8192-block journal on a 256 MiB ext3
    /// filesystem has nowhere contiguous to go, and demanding one run fails a
    /// format that should succeed.
    fn alloc_runs(&mut self, goal: u64, count: u64) -> Result<Vec<Run>> {
        let mut runs: Vec<Run> = Vec::new();
        let mut found = 0u64;

        let ratio = 1u64 << self.cluster_bits;
        for start in [goal, self.first_data_block] {
            // A goal names a cluster, as `ext2fs_new_block3` masks it.
            let mut block = self.cluster_start(start);
            while found < count && block < self.blocks_count {
                if self.taken(block) {
                    block = self.next_cluster(block);
                    continue;
                }
                // Extend this run a cluster at a time as far as the free
                // space goes; the last cluster may be only partly used.
                let run_start = block;
                let mut len = 0u64;
                while block < self.blocks_count && !self.taken(block) && found + len < count {
                    len += ratio.min(count - found - len).min(self.blocks_count - block);
                    block = self.next_cluster(block);
                }
                runs.push(Run {
                    start: run_start,
                    len,
                });
                // Record it so the next probe sees these blocks as taken.
                self.runs.push(Run {
                    start: run_start,
                    len,
                });
                found += len;
            }
            if found >= count {
                return Ok(runs);
            }
        }

        Err(Error::DeviceTooSmall {
            available: self.blocks_count,
            needed: count,
            block_size: self.block_size,
        })
    }

    /// `ext2fs_new_range(fs, 0, goal, max, ...)`: the first free block at
    /// or after `goal` (from the start of the filesystem when there is none
    /// past it), and as many free blocks after it as there are, up to `max`.
    /// Under bigalloc, whole free clusters from a cluster boundary.
    fn alloc_range(&mut self, goal: u64, max: u64) -> Result<Run> {
        let ratio = 1u64 << self.cluster_bits;
        for start in [goal, self.first_data_block] {
            let mut block = self.cluster_start(start);
            while block < self.blocks_count {
                if self.taken(block) {
                    block = self.next_cluster(block);
                    continue;
                }
                let run_start = block;
                let mut len = 0u64;
                while block < self.blocks_count && !self.taken(block) && len < max {
                    len += ratio.min(max - len).min(self.blocks_count - block);
                    block = self.next_cluster(block);
                }
                let run = Run {
                    start: run_start,
                    len,
                };
                self.runs.push(run);
                return Ok(run);
            }
        }
        Err(Error::DeviceTooSmall {
            available: self.blocks_count,
            needed: max,
            block_size: self.block_size,
        })
    }

    /// Allocate `len` contiguous free blocks at or after `goal`, falling back
    /// to the start of the filesystem if the tail cannot hold them.
    fn alloc(&mut self, goal: u64, len: u64) -> Result<u64> {
        for start in [goal, self.first_data_block] {
            let mut block = self.cluster_start(start);
            'scan: while block + len <= self.blocks_count {
                // Each cluster the run touches must be free.
                let mut at = block;
                while at < block + len {
                    if self.taken(at) {
                        block = self.next_cluster(at);
                        continue 'scan;
                    }
                    at = self.next_cluster(at);
                }
                self.runs.push(Run { start: block, len });
                return Ok(block);
            }
        }
        Err(Error::DeviceTooSmall {
            available: self.blocks_count,
            needed: len,
            block_size: self.block_size,
        })
    }
}

/// A block map built from indirect blocks, for filesystems without extents.
///
/// ext2 and ext3 reach beyond twelve blocks through a single, double and
/// triple indirect block. Those blocks are themselves allocated from the
/// filesystem and counted against the inode, which is why this is built during
/// planning rather than at write time.
#[derive(Debug, Default)]
struct IndirectMap {
    pointers: [u32; crate::structs::inode::N_BLOCKS],
    /// Indirect blocks to write, as (block number, the pointers it holds).
    blocks: Vec<(u64, Vec<u32>)>,
}

impl IndirectMap {
    /// Blocks spent on the indirect blocks themselves.
    fn overhead(&self) -> u64 {
        self.blocks.len() as u64
    }
}

/// Collapse a list of blocks into contiguous runs.
fn runs_of(blocks: &[u64]) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for &block in blocks {
        match runs.last_mut() {
            Some(last) if last.start + last.len == block => last.len += 1,
            _ => runs.push(Run {
                start: block,
                len: 1,
            }),
        }
    }
    runs
}

/// Allocate a block-mapped file, interleaving its indirect blocks with its
/// data the way `mke2fs` does.
///
/// The order is not incidental. Walking the file logically and taking the next
/// free block each time — data, then the indirect block at the moment it is
/// first needed, then more data — is what produces a map like
/// `(0-11):786-797, (IND):798, (12-267):799-1054, (DIND):1055, …`, and it keeps
/// each indirect block next to the data it points at. Allocating all the data
/// first and the indirect blocks afterwards is equally valid and reads worse.
fn alloc_indirect_file<F: Fn(u64) -> bool>(
    alloc: &mut Allocator<F>,
    goal: u64,
    count: u32,
    block_size: u32,
) -> Result<(Vec<u64>, IndirectMap)> {
    use crate::structs::inode::{N_BLOCKS, NDIR_BLOCKS};

    let per_block = (block_size / 4) as usize;
    let mut data: Vec<u64> = Vec::with_capacity(count as usize);
    let mut map = IndirectMap {
        pointers: [0u32; N_BLOCKS],
        blocks: Vec::new(),
    };
    let mut cursor = goal;
    let take = |alloc: &mut Allocator<F>, cursor: &mut u64| -> Result<u64> {
        let block = alloc.alloc(*cursor, 1)?;
        *cursor = block + 1;
        Ok(block)
    };

    // The twelve direct blocks.
    for i in 0..NDIR_BLOCKS.min(count as usize) {
        let block = take(alloc, &mut cursor)?;
        map.pointers[i] = block as u32;
        data.push(block);
    }
    if data.len() as u32 >= count {
        return Ok((data, map));
    }

    // One single indirect block, then the data it covers.
    let ind = take(alloc, &mut cursor)?;
    map.pointers[NDIR_BLOCKS] = ind as u32;
    let mut entries = Vec::new();
    while entries.len() < per_block && (data.len() as u32) < count {
        let block = take(alloc, &mut cursor)?;
        entries.push(block as u32);
        data.push(block);
    }
    map.blocks.push((ind, entries));
    if data.len() as u32 >= count {
        return Ok((data, map));
    }

    // A double indirect block, then a single indirect block and its data,
    // repeatedly.
    let dind = take(alloc, &mut cursor)?;
    map.pointers[NDIR_BLOCKS + 1] = dind as u32;
    let mut children = Vec::new();
    while (data.len() as u32) < count && children.len() < per_block {
        let child = take(alloc, &mut cursor)?;
        let mut child_entries = Vec::new();
        while child_entries.len() < per_block && (data.len() as u32) < count {
            let block = take(alloc, &mut cursor)?;
            child_entries.push(block as u32);
            data.push(block);
        }
        map.blocks.push((child, child_entries));
        children.push(child as u32);
    }
    map.blocks.push((dind, children));

    if (data.len() as u32) < count {
        return Err(Error::invalid(format!(
            "a {count}-block file exceeds what double indirection addresses at \
             {block_size}-byte blocks"
        )));
    }

    Ok((data, map))
}

/// Map `blocks` — a file's physical blocks in logical order — through direct
/// and indirect pointers, allocating indirect blocks with `alloc_one`.
fn build_indirect(
    blocks: &[u64],
    block_size: u32,
    mut alloc_one: impl FnMut() -> Result<u64>,
) -> Result<IndirectMap> {
    use crate::structs::inode::{N_BLOCKS, NDIR_BLOCKS};

    let len = blocks.len() as u32;
    let per_block = (block_size / 4) as usize;
    let mut map = IndirectMap {
        pointers: [0u32; N_BLOCKS],
        blocks: Vec::new(),
    };

    let mut next = 0u32;
    let take = |n: usize, next: &mut u32| -> Vec<u32> {
        let mut out = Vec::new();
        while out.len() < n && *next < len {
            out.push(blocks[*next as usize] as u32);
            *next += 1;
        }
        out
    };

    for slot in map.pointers.iter_mut().take(NDIR_BLOCKS) {
        if next >= len {
            break;
        }
        *slot = blocks[next as usize] as u32;
        next += 1;
    }

    if next < len {
        let ind = alloc_one()?;
        map.pointers[NDIR_BLOCKS] = ind as u32;
        let entries = take(per_block, &mut next);
        map.blocks.push((ind, entries));
    }

    if next < len {
        let dind = alloc_one()?;
        map.pointers[NDIR_BLOCKS + 1] = dind as u32;
        let mut children = Vec::new();
        while next < len && children.len() < per_block {
            let ind = alloc_one()?;
            let entries = take(per_block, &mut next);
            map.blocks.push((ind, entries));
            children.push(ind as u32);
        }
        map.blocks.push((dind, children));
    }

    if next < len {
        let tind = alloc_one()?;
        map.pointers[NDIR_BLOCKS + 2] = tind as u32;
        let mut grandchildren = Vec::new();
        while next < len && grandchildren.len() < per_block {
            let dind = alloc_one()?;
            let mut children = Vec::new();
            while next < len && children.len() < per_block {
                let ind = alloc_one()?;
                let entries = take(per_block, &mut next);
                map.blocks.push((ind, entries));
                children.push(ind as u32);
            }
            map.blocks.push((dind, children));
            grandchildren.push(dind as u32);
        }
        map.blocks.push((tind, grandchildren));
    }

    if next < len {
        return Err(Error::invalid(format!(
            "a {len}-block file exceeds what triple indirection addresses at {block_size}-byte blocks"
        )));
    }

    Ok(map)
}

/// Where to start looking for room for the journal.
///
/// `get_midpoint_journal_block()` in `lib/ext2fs/mkjournal.c`. Not simply the
/// middle of the filesystem: it takes the group the midpoint falls in, looks at
/// that group and its neighbours, and picks whichever has the most free blocks.
/// On a 64 MiB ext4 filesystem that lands the journal at block 16385 rather
/// than 30720 — the group either side of the midpoint carries a superblock
/// backup, and the emptier neighbour wins.
fn midpoint_journal_block<F: Fn(u64) -> bool>(geom: &Geometry, alloc: &Allocator<F>) -> u64 {
    // Free blocks in a group, counted the way things stand right now: after
    // the root directory, lost+found and the resize inode have been placed,
    // and before the journal is.
    // Counted in clusters, as `ext2fs_bg_free_blocks_count` holds them.
    let free_in = |group: u32| -> u64 {
        let first = geom.group_first_block(group);
        let last = geom.group_last_block(group);
        (first..=last)
            .step_by(geom.cluster_ratio() as usize)
            .filter(|&b| !alloc.taken(b))
            .count() as u64
    };

    let midpoint = (geom.blocks_count - geom.first_data_block as u64) / 2;
    let mut group = ((midpoint.saturating_sub(geom.first_data_block as u64))
        / geom.blocks_per_group as u64) as u32;
    group = group.min(geom.group_count - 1);

    let log_flex = 1u32 << geom.log_groups_per_flex;
    let start;
    if geom.log_groups_per_flex > 0 && group > log_flex {
        // Snap to the start of the flex group, then walk forward past any that
        // are entirely full.
        group &= !(log_flex - 1);
        while group < geom.group_count && free_in(group) == 0 {
            group += 1;
        }
        if group == geom.group_count {
            group = 0;
        }
        start = group;
    } else {
        start = if group > 0 { group - 1 } else { group };
    }
    let end = if group + 1 < geom.group_count {
        group + 1
    } else {
        group
    };

    // The emptiest of the candidates, ties going to the earliest.
    let mut best = start;
    let mut best_free = free_in(start);
    for candidate in start + 1..=end {
        let free = free_in(candidate);
        if free > best_free {
            best = candidate;
            best_free = free;
        }
    }

    geom.group_first_block(best)
}

/// `EXT4_ORPHAN_BLOCK_MAGIC`
pub const ORPHAN_BLOCK_MAGIC: u32 = 0x0b10_ca04;

/// The largest default orphan file before 1.47.4: 512 blocks.
pub const MAX_ORPHAN_FILE_BLOCKS: u32 = 512;

/// Bytes of `ext4_orphan_block_tail`, at the end of every orphan file block.
pub const ORPHAN_TAIL_LEN: usize = 8;

/// `ext2fs_default_orphan_file_blocks()` — how large an orphan file to make,
/// rounded up to whole clusters, as the release `release` sizes it.
///
/// Up to 1.47.3: 32 blocks below 128Ki blocks, then a 4096th of the
/// filesystem, then 512 from 2Mi blocks. 1.47.4 divides by the block size
/// instead of 4096, and from 2Mi blocks takes
/// `EXT4_DEFAULT_ORPHAN_FILE_SIZE / fs->blocksize` with the macro
/// `2 << 20` unparenthesised: `2 << (20 / blocksize)`, which is 2.
pub fn default_orphan_file_blocks(
    blocks_count: u64,
    block_size: u32,
    cluster_ratio: u64,
    release: E2fsprogs,
) -> u32 {
    let blks = match release {
        E2fsprogs::V1_47_3 => {
            if blocks_count < 128 * 1024 {
                32
            } else if blocks_count < 2 * 1024 * 1024 {
                blocks_count / 4096
            } else {
                MAX_ORPHAN_FILE_BLOCKS as u64
            }
        }
        _ => {
            if blocks_count < 128 * 1024 {
                32
            } else if blocks_count < 2 << 20 {
                blocks_count / block_size as u64
            } else {
                2 << (20 / block_size)
            }
        }
    };
    let mask = cluster_ratio - 1;
    let blks = (blks + mask) & !mask;
    match release {
        E2fsprogs::V1_47_3 => blks as u32,
        // 1.47.4's `ext2fs_create_orphan_file` caps the file at
        // `EXT4_MAX_ORPHAN_FILE_SIZE` (8 MiB), after the rounding: with
        // clusters over 8 MiB it is less than one cluster.
        _ => blks.min(MAX_ORPHAN_FILE_BYTES / block_size as u64) as u32,
    }
}

/// `ext2fs_inode_size_set` turns on `large_file` for an inode of 2 GiB or
/// more (`ext2fs_needs_large_file_feature`): with `-O ^large_file` the
/// resize inode at 4 KiB blocks (just over 4 GiB) and a journal of 2 GiB
/// or more bring it back, as mke2fs writes them.
fn needs_large_file(g: &Geometry, plan: &Plan) -> RoCompatFeatures {
    let block_size = g.block_size as u64;
    let apb = block_size / 4;
    let resize = plan.resize_dind.map_or(0, |_| {
        (apb * apb + apb + crate::structs::inode::NDIR_BLOCKS as u64) * block_size
    });
    let journal = plan.journal_start.map_or(0, |_| plan.journal_blocks as u64 * block_size);
    if resize.max(journal) >= 0x8000_0000 {
        RoCompatFeatures::LARGE_FILE
    } else {
        RoCompatFeatures::empty()
    }
}

/// `EXT4_MAX_ORPHAN_FILE_SIZE` (1.47.4).
const MAX_ORPHAN_FILE_BYTES: u64 = 8 << 20;

/// Inode slots one orphan block can track.
fn inodes_per_orphan_block(block_size: u32) -> usize {
    (block_size as usize - ORPHAN_TAIL_LEN) / 4
}

/// Build one orphan file block: zeroed slots, then the magic and checksum.
fn orphan_block(
    block_size: u32,
    seed: u32,
    inum: u32,
    generation: u32,
    physical: u64,
    metadata_csum: bool,
) -> Vec<u8> {
    let mut buf = vec![0u8; block_size as usize];
    let tail = block_size as usize - ORPHAN_TAIL_LEN;
    put_u32(&mut buf, tail, ORPHAN_BLOCK_MAGIC);

    if metadata_csum {
        // Seeded with the inode, its generation and the block's own number, so
        // a block cannot be moved or replayed somewhere else unnoticed.
        let mut crc = csum::crc32c(seed, &inum.to_le_bytes());
        crc = csum::crc32c(crc, &generation.to_le_bytes());
        crc = csum::crc32c(crc, &physical.to_le_bytes());
        crc = csum::crc32c(crc, &buf[..inodes_per_orphan_block(block_size) * 4]);
        put_u32(&mut buf, tail + 4, crc);
    }
    buf
}

/// The `i_block` image for an extent-mapped journal.
///
/// Four extents fit inside the inode. Beyond that the inode holds a depth-1
/// header and a single index pointing at `leaf`, which carries the extents.
fn journal_inode_i_block(
    extents: &[Extent],
    leaf: Option<u64>,
    block_size: u32,
) -> Result<[u8; crate::structs::inode::I_BLOCK_LEN]> {
    match leaf {
        None => extent::build_inline(extents),
        Some(leaf_block) => {
            let mut out = [0u8; crate::structs::inode::I_BLOCK_LEN];
            let header = extent::ExtentHeader {
                entries: 1,
                max: extent::ExtentHeader::max_entries(extent::INLINE_LEN, false),
                depth: 1,
                generation: 0,
            };
            header.encode_into(&mut out);
            let idx = extent::ExtentIdx {
                block: 0,
                leaf: leaf_block,
            };
            idx.encode_into(&mut out[extent::HEADER_LEN..extent::HEADER_LEN + extent::ENTRY_LEN]);
            // `extent_node_split` moves the root's four extents to the leaf
            // and overwrites only the first slot with the index: the other
            // three keep the second to fourth extents, as `mke2fs` leaves
            // them (`debugfs inode_dump -b <8>` at 200 GiB).
            for (slot, e) in extents.iter().enumerate().take(4).skip(1) {
                let at = extent::HEADER_LEN + slot * extent::ENTRY_LEN;
                e.encode_into(&mut out[at..at + extent::ENTRY_LEN]);
            }
            let _ = block_size;
            Ok(out)
        }
    }
}

/// The extent leaf block's contents, when the journal needs one.
fn journal_extent_leaf_block(extents: &[Extent], block_size: u32, with_tail: bool) -> Vec<u8> {
    let mut buf = vec![0u8; block_size as usize];
    let header = extent::ExtentHeader {
        entries: extents.len() as u16,
        max: extent::ExtentHeader::max_entries(block_size as usize, with_tail),
        depth: 0,
        generation: 0,
    };
    header.encode_into(&mut buf);
    for (i, ext) in extents.iter().enumerate() {
        let at = extent::HEADER_LEN + i * extent::ENTRY_LEN;
        ext.encode_into(&mut buf[at..at + extent::ENTRY_LEN]);
    }
    buf
}

/// Format `dev` according to `params`.
///
/// The device is written in place; everything previously on it is lost.
pub async fn format<D: BlockDevice + ?Sized>(dev: &D, params: &Params) -> Result<Report> {
    // The device knows its own sector size, and it is a floor: a caller may
    // raise it — building an image in a file for a 4 KiB-sector drive — but
    // never lower it, because a block smaller than the device's sector cannot
    // be written at all. `mke2fs` refuses a block size below the logical
    // sector for the same reason. A caller passing 512 for a volume that
    // reports 4096 was getting 1 KiB blocks on a device that could not take
    // them (#5).
    let mut params = params.clone();
    params.sector_size = Some(
        params
            .sector_size
            .unwrap_or(0)
            .max(dev.logical_sector_size()),
    );
    let params = &params;
    let plan = plan(dev.size(), params)?;
    write_filesystem(dev, &plan).await
}

/// Work out the whole layout without touching the device.
///
/// Separated so the plan can be inspected and tested — and diffed against a
/// reference filesystem — without writing anything.
fn plan(device_size: u64, params: &Params) -> Result<Plan> {
    let geom = Geometry::compute(device_size, params)?;

    let uuid = params.uuid.unwrap_or_else(|| *uuid::Uuid::new_v4().as_bytes());
    let hash_seed_bytes = params
        .hash_seed
        .unwrap_or_else(|| *uuid::Uuid::new_v4().as_bytes());
    let mut hash_seed = [0u32; 4];
    for (i, seed) in hash_seed.iter_mut().enumerate() {
        *seed = u32::from_le_bytes([
            hash_seed_bytes[i * 4],
            hash_seed_bytes[i * 4 + 1],
            hash_seed_bytes[i * 4 + 2],
            hash_seed_bytes[i * 4 + 3],
        ]);
    }

    let mkfs_time = params.mkfs_time.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    });

    let label = params.label.clone().unwrap_or_default();

    let csum_scheme = if geom
        .features
        .ro_compat
        .contains(RoCompatFeatures::METADATA_CSUM)
    {
        GroupDescCsum::Crc32c
    } else if geom.features.ro_compat.contains(RoCompatFeatures::GDT_CSUM) {
        GroupDescCsum::Crc16
    } else {
        GroupDescCsum::None
    };

    // The seed is derived from the UUID whenever crc32c is in play — stored
    // in the superblock under `csum_seed`, recomputed by every reader without
    // it — and is nothing at all under crc16 or no checksums.
    let csum_seed = if geom.features.incompat.contains(IncompatFeatures::CSUM_SEED)
        || csum_scheme == GroupDescCsum::Crc32c
    {
        csum::seed_from_uuid(&uuid)
    } else {
        0
    };

    // Allocate the non-metadata blocks in the order mke2fs does: the root
    // directory first, then lost+found, then the resize inode's indirect
    // block, then the journal near the middle of the filesystem.
    // Metadata placement is the same question the bitmaps ask, so it is asked
    // the same way. Runs are cached per flex group: the allocator walks many
    // blocks looking for room for the journal, and recomputing placement for
    // each one would be needlessly quadratic.
    let metadata_probe = {
        let geom = geom.clone();
        // The flex group last asked about, and its metadata runs.
        type PlacementCache = Option<(u32, Vec<(u64, u64)>)>;
        let cache: std::cell::RefCell<PlacementCache> = std::cell::RefCell::new(None);
        move |block: u64| -> bool {
            let g = &geom;
            if g.in_super_region(block) {
                return true;
            }
            let group =
                ((block - g.first_data_block as u64) / g.blocks_per_group as u64) as u32;
            let flex_first = g.flex_first_group(group);

            let mut cache = cache.borrow_mut();
            if cache.as_ref().map(|(f, _)| *f) != Some(flex_first) {
                match g.flex_metadata_runs(group) {
                    Ok(runs) => *cache = Some((flex_first, runs)),
                    Err(_) => return true,
                }
            }
            cache
                .as_ref()
                .map(|(_, runs)| {
                    runs.iter()
                        .any(|&(start, len)| block >= start && block < start + len)
                })
                .unwrap_or(true)
        }
    };

    let mut alloc = Allocator {
        blocks_count: geom.blocks_count,
        first_data_block: geom.first_data_block as u64,
        block_size: geom.block_size,
        cluster_bits: geom.cluster_bits(),
        runs: Vec::new(),
        metadata: metadata_probe,
    };

    let first_data = geom.first_data_block as u64;
    let root_block = alloc.alloc(first_data, 1)?;

    // lost+found is grown to 16 KiB, but never past the 12 direct block
    // pointers a classic inode has. `create_lost_and_found()` in mke2fs.c.
    // mke2fs `create_lost_and_found`: grown a block at a time until it is
    // 16 KiB *and* at least two blocks, at most 12 (the direct blocks).
    let lost_found_blocks = (16 * 1024u32).div_ceil(geom.block_size).clamp(2, 12);
    let lost_found_start = alloc.alloc(first_data, lost_found_blocks as u64)?;

    // Made with the feature, reserved descriptor blocks or not: a filesystem
    // too small for any has a double indirect block that points at nothing,
    // which is what the kernel wants to find when it grows past the
    // descriptor blocks there are (`ext4_convert_meta_bg`, #88).
    // `ext2fs_create_resize_inode`'s goal for the double indirect block:
    // past where group 0's superblock, descriptors, reserved descriptors,
    // two bitmaps and inode table would sit unpacked. Under packed flex_bg
    // metadata that is inside it, and the first free block after it is the
    // first free block of all; with a flex gap (#62, 4 MiB) it is not.
    let resize_dind = if geom.features.compat.contains(CompatFeatures::RESIZE_INODE) {
        let goal = first_data
            + geom.desc_blocks as u64
            + geom.reserved_gdt_blocks as u64
            + 2
            + geom.itable_blocks_per_group as u64;
        Some(alloc.alloc(goal, 1)?)
    } else {
        None
    };

    let requested = match params.journal {
        _ if !geom.features.compat.contains(CompatFeatures::HAS_JOURNAL) => None,
        JournalSize::None | JournalSize::Default => None,
        JournalSize::Blocks(n) => Some(n as u64),
        JournalSize::Megabytes(mb) => Some(mb as u64 * 1024 / (geom.block_size as u64 / 1024)),
    };
    // An asked-for size is bounded as `figure_journal_size` bounds it, before
    // anything is written: 1024 to 10,240,000 blocks with the fast-commit
    // area, and at most half the blocks free after the metadata.
    let default_fc = if geom.features.compat.contains(CompatFeatures::FAST_COMMIT) {
        journal::default_fc_blocks(geom.blocks_count).unwrap_or(0) as u64
    } else {
        0
    };
    if let Some(n) = requested {
        let total = n + default_fc;
        if !(1024..=10_240_000).contains(&total) {
            return Err(Error::InvalidParams(format!(
                "The total requested journal size is {total} blocks; it must be between \
                 1024 and 10240000 blocks"
            )));
        }
        if total > geom.blocks_count.saturating_sub(geom.overhead_blocks()) / 2 {
            return Err(Error::InvalidParams(
                "Total journal size too big for filesystem".into(),
            ));
        }
    }
    let journal_blocks = match params.journal {
        _ if !geom.features.compat.contains(CompatFeatures::HAS_JOURNAL) => 0,
        JournalSize::None => 0,
        JournalSize::Blocks(_) | JournalSize::Megabytes(_) => requested.unwrap_or(0) as u32,
        JournalSize::Default => journal::default_journal_blocks(geom.blocks_count).unwrap_or(0),
    };
    // `-O fast_commit`: the fast-commit area follows the log inside the
    // journal inode, and the journal superblock's `s_maxlen` covers both, as
    // `mke2fs` lays it out (#21).
    let journal_fc_blocks = if journal_blocks > 0
        && geom.features.compat.contains(CompatFeatures::FAST_COMMIT)
    {
        journal::default_fc_blocks(geom.blocks_count).unwrap_or(0)
    } else {
        0
    };
    let journal_blocks = journal_blocks + journal_fc_blocks;
    let extents = geom.features.incompat.contains(IncompatFeatures::EXTENTS);
    let mut journal_indirect = IndirectMap::default();
    let mut journal_runs: Vec<Run> = Vec::new();
    let mut journal_extents: Vec<Extent> = Vec::new();
    // Four extents fit inside an inode. More than that needs a leaf block, and
    // the inode becomes a one-level tree pointing at it.
    let inline_max = extent::ExtentHeader::max_entries(extent::INLINE_LEN, false) as usize;
    let mut journal_extent_leaf = None;
    let journal_start = if journal_blocks > 0 {
        // An extent-mapped journal is one contiguous run placed near the middle
        // of the filesystem. A block-mapped one is allocated block by block
        // from the first free block with its indirect blocks interleaved,
        // which is what mke2fs produces and what keeps each indirect block
        // beside the data it describes.
        let ordered: Vec<u64> = if extents {
            // `ext2fs_fallocate`, as `mke2fs` creates the journal: one extent
            // at a time, each the free run at the first free block from where
            // the last ended, up to `EXT_INIT_MAX_LEN` (32768 blocks, a whole
            // number of clusters). Inserting the fifth splits the inode's
            // root, and the leaf is allocated then, aimed one cluster before
            // the first extent (`extent_node_split`): 200 GiB puts a 1 GiB
            // journal in eight 32768-block extents from 26247168 and the leaf
            // at 26247167.
            let ratio = geom.cluster_ratio();
            let max_len = extent::INIT_MAX_LEN as u64 & !(ratio - 1);
            let mut pblk = midpoint_journal_block(&geom, &alloc);
            let mut remaining = journal_blocks as u64;
            let mut logical = 0u32;
            while remaining > 0 {
                let run = alloc.alloc_range(pblk, remaining.min(max_len))?;
                journal_runs.push(run);
                journal_extents.push(Extent {
                    block: logical,
                    len: run.len as u16,
                    start: run.start,
                });
                if journal_extents.len() == inline_max + 1 {
                    let goal = journal_extents[0].start.saturating_sub(ratio) & !(ratio - 1);
                    journal_extent_leaf = Some(alloc.alloc(goal, 1)?);
                }
                logical += run.len as u32;
                remaining -= run.len;
                pblk = run.start + run.len;
            }
            journal_runs
                .iter()
                .flat_map(|r| r.start..r.start + r.len)
                .collect()
        } else {
            let (data, map) = alloc_indirect_file(
                &mut alloc,
                geom.first_data_block as u64,
                journal_blocks,
                geom.block_size,
            )?;
            journal_indirect = map;
            journal_runs = runs_of(&data);
            data
        };
        ordered.first().copied()
    } else {
        None
    };

    // The orphan file tracks inodes awaiting deletion so a crash does not
    // strand them. It takes the first inode after lost+found.
    let orphan_blocks = if geom.features.compat.contains(CompatFeatures::ORPHAN_FILE) {
        default_orphan_file_blocks(
            geom.blocks_count,
            geom.block_size,
            geom.cluster_ratio(),
            params.e2fsprogs,
        )
    } else {
        0
    };
    let mut orphan_runs: Vec<Run> = Vec::new();
    let mut orphan_extents: Vec<Extent> = Vec::new();
    let mut orphan_indirect = IndirectMap::default();
    let orphan_inode = if orphan_blocks > 0 {
        orphan_runs = alloc.alloc_runs(geom.first_data_block as u64, orphan_blocks as u64)?;
        let ordered: Vec<u64> = orphan_runs
            .iter()
            .flat_map(|r| r.start..r.start + r.len)
            .collect();
        if extents {
            let mut logical = 0u32;
            for run in &orphan_runs {
                orphan_extents.push(Extent {
                    block: logical,
                    len: run.len as u16,
                    start: run.start,
                });
                logical += run.len as u32;
            }
        } else {
            let first_data = geom.first_data_block as u64;
            orphan_indirect =
                build_indirect(&ordered, geom.block_size, || alloc.alloc(first_data, 1))?;
        }
        Some(superblock::GOOD_OLD_FIRST_INO + 1)
    } else {
        None
    };

    // Multiple mount protection: one block, somewhere in the middle of the
    // filesystem so a stray write to the start does not take the fence with it.
    let (mmp_block, mmp_update_interval) =
        if geom.features.incompat.contains(IncompatFeatures::MMP) {
            let goal = geom.blocks_count / 2;
            let block = alloc.alloc(goal, 1)?;
            let interval = params
                .mmp_update_interval
                .unwrap_or(crate::mmp::UPDATE_INTERVAL)
                .clamp(crate::mmp::MIN_CHECK_INTERVAL, crate::mmp::MAX_UPDATE_INTERVAL);
            (Some(block), interval)
        } else {
            (None, 0)
        };

    let orphan_extent_leaf = if extents && orphan_extents.len() > inline_max {
        Some(alloc.alloc(geom.first_data_block as u64, 1)?)
    } else {
        None
    };
    let mut orphan_i_block = [0u8; crate::structs::inode::I_BLOCK_LEN];
    if orphan_inode.is_some() {
        if extents {
            orphan_i_block =
                journal_inode_i_block(&orphan_extents, orphan_extent_leaf, geom.block_size)?;
        } else {
            let mut probe = Inode::default();
            probe.set_block_pointers(&orphan_indirect.pointers);
            orphan_i_block = probe.block;
        }
    }

    // The journal inode's block map, computed here so the superblock can carry
    // the backup copy of it that mke2fs records in s_jnl_blocks.
    let mut journal_i_block = [0u8; crate::structs::inode::I_BLOCK_LEN];
    if journal_start.is_some() {
        if extents {
            journal_i_block = journal_inode_i_block(
                &journal_extents,
                journal_extent_leaf,
                geom.block_size,
            )?;
        } else {
            let mut probe = Inode::default();
            probe.set_block_pointers(&journal_indirect.pointers);
            journal_i_block = probe.block;
        }
    }

    // `s_overhead_clusters` as mke2fs 1.47 records it: the clusters in use
    // once the tables are allocated (`ext2fs_count_used_clusters`, before the
    // root directory), plus the journal's and fast-commit area's clusters,
    // plus `EXT2FS_NUM_B2C(s_first_data_block)` — block 0 of a 1 KiB
    // filesystem. 1332 at 4 MiB with fast_commit, 9499 for the 64 MiB golden
    // (#62), 579 for 1 GiB with 64 KiB clusters (#12). Stored in 32 bits as
    // `mke2fs` assigns it: truncated.
    let overhead_clusters = (geom.overhead_clusters()?
        + (journal_blocks as u64).div_ceil(geom.cluster_ratio())
        + (geom.first_data_block as u64).div_ceil(geom.cluster_ratio()))
        as u32;

    Ok(Plan {
        geom,
        uuid,
        hash_seed,
        mkfs_time,
        label,
        runs: alloc.runs,
        root_block,
        lost_found_start,
        lost_found_blocks,
        resize_dind,
        journal_start,
        journal_blocks,
        journal_fc_blocks,
        journal_runs,
        journal_extents,
        journal_extent_leaf,
        journal_indirect,
        journal_i_block,
        orphan_inode,
        orphan_runs,
        orphan_i_block,
        orphan_extent_leaf,
        orphan_indirect,
        mmp_block,
        mmp_update_interval,
        csum_scheme,
        csum_seed,
        lazy_itable: params.lazy_itable_init,
        zeroed_medium: params.zeroed_medium,
        resuid: params.resuid,
        resgid: params.resgid,
        concurrency: params.concurrency,
        overhead_clusters,
    })
}

/// Per-group accounting, computed once and used for both the bitmaps and the
/// group descriptors.
struct GroupState {
    desc: GroupDesc,
    block_bitmap: Vec<u8>,
    inode_bitmap: Vec<u8>,
}

/// Build one group's bitmaps and descriptor.
fn build_group(plan: &Plan, group: u32) -> Result<GroupState> {
    let g = &plan.geom;
    let layout = g.group(group)?;
    let block_size = g.block_size as usize;

    // Block bitmap: one bit per block in the group, padded to a full block with
    // ones so nothing past the end of the group is ever considered free.
    //
    // Built by marking ranges rather than asking a predicate per block. The
    // difference is not cosmetic: a 1 TiB filesystem has 268 million blocks,
    // and one placement query each would dominate the whole format.
    //
    // Under bigalloc (#12) a bit is a cluster, set when any block of it is
    // in use: `mke2fs` places the tables on a block bitmap and then
    // converts it (`ext2fs_convert_subcluster_bitmap`).
    let mut block_bitmap = vec![0u8; block_size];
    let group_blocks = g.blocks_per_group as u64;
    let bits = g.cluster_bits();

    let mark = |from: u64, to_exclusive: u64, bitmap: &mut Vec<u8>| {
        // Clamp to this group's own window before setting anything.
        let lo = from.max(layout.first_block);
        let hi = to_exclusive.min(layout.first_block + group_blocks);
        if lo >= hi {
            return;
        }
        for i in (lo - layout.first_block) >> bits..=(hi - 1 - layout.first_block) >> bits {
            bitmap[(i / 8) as usize] |= 1 << (i % 8);
        }
    };

    // Superblock copy, descriptor blocks and reserved descriptor blocks at the
    // front of this group. Not guarded on `has_super`: under meta_bg the last
    // group of a meta block group holds a descriptor block copy without
    // carrying a superblock backup, and that block is in use all the same.
    {
        let start = g.group_first_block(layout.group);
        mark(
            start,
            start + g.super_overhead(layout.group) as u64,
            &mut block_bitmap,
        );
    }
    // Bitmaps and inode tables of this group's flex group.
    for (start, len) in g.flex_metadata_runs(layout.group)? {
        mark(start, start + len, &mut block_bitmap);
    }
    // The root directory, lost+found, resize indirect block and journal.
    for run in &plan.runs {
        mark(run.start, run.start + run.len, &mut block_bitmap);
    }
    // Anything past the end of a short final group is not a block at all.
    mark(
        layout.last_block + 1,
        layout.first_block + group_blocks,
        &mut block_bitmap,
    );

    let used_blocks: u32 = block_bitmap
        .iter()
        .take((g.clusters_per_group as usize).div_ceil(8))
        .map(|b| b.count_ones())
        .sum::<u32>();
    // Free clusters: blocks without bigalloc.
    let free_blocks = g.clusters_per_group - used_blocks;

    // Bits past clusters_per_group in the final bitmap block belong to no
    // cluster.
    for bit in g.clusters_per_group as usize..block_size * 8 {
        block_bitmap[bit / 8] |= 1 << (bit % 8);
    }

    // Inode bitmap: inodes 1 through first_ino-1 are reserved, and lost+found
    // takes the first non-reserved one.
    let mut inode_bitmap = vec![0u8; block_size];
    let mut free_inodes = g.inodes_per_group;
    let mut used_dirs = 0u32;
    if group == 0 {
        let reserved = superblock::GOOD_OLD_FIRST_INO - 1; // inodes 1..=10
        for i in 0..reserved {
            inode_bitmap[(i / 8) as usize] |= 1 << (i % 8);
            free_inodes -= 1;
        }
        // lost+found, inode 11.
        let lpf = superblock::GOOD_OLD_FIRST_INO - 1;
        inode_bitmap[(lpf / 8) as usize] |= 1 << (lpf % 8);
        free_inodes -= 1;
        used_dirs = 2; // root and lost+found

        // The orphan file, inode 12, is a regular file and not a directory.
        if let Some(orphan) = plan.orphan_inode {
            let bit = (orphan - 1) as u64;
            inode_bitmap[(bit / 8) as usize] |= 1 << (bit % 8);
            free_inodes -= 1;
        }
    }
    for bit in g.inodes_per_group as usize..block_size * 8 {
        inode_bitmap[bit / 8] |= 1 << (bit % 8);
    }

    // Inodes never yet used, counted from the end of the table. e2fsck uses it
    // to skip reading the tail, and it is what makes a lazily written inode
    // table safe.
    let used_inodes = g.inodes_per_group - free_inodes;
    let itable_unused = if plan.csum_scheme == GroupDescCsum::None {
        0
    } else {
        g.inodes_per_group - used_inodes
    };

    // Group flags, exactly as `ext2fs_initialize()` and `mke2fs.c` set them.
    let mut flags = 0u16;

    // INODE_ZEROED says the table on disk really is zeroed, so the kernel need
    // not do it. Set whenever the table was written, checksums or not — which
    // is why a plain ext2 filesystem carries it and nothing else.
    if !plan.lazy_itable {
        flags |= bg_flags::INODE_ZEROED;
    }

    // The UNINIT flags only mean anything where a group descriptor checksum
    // can vouch for them.
    if plan.csum_scheme != GroupDescCsum::None {
        if used_inodes == 0 {
            flags |= bg_flags::INODE_UNINIT;
        }
        // Never on the last group: its bitmap carries padding bits for the
        // blocks past the end of the filesystem, so it cannot be reconstructed
        // from the geometry alone.
        // `ext2fs_initialize` sets it on a group with no superblock or
        // descriptor copy; `ext2fs_allocate_group_table` clears it only
        // where flex_bg puts another group's tables, and each later
        // allocation (root, journal, ...) where it lands. Without flex_bg a
        // group's own bitmaps and table leave it set: the kernel and e2fsck
        // rebuild them from the geometry.
        let uninit = if g.log_groups_per_flex == 0 {
            g.super_overhead(layout.group) == 0
                && !plan.runs.iter().any(|r| {
                    r.start < layout.first_block + group_blocks
                        && r.start + r.len > layout.first_block
                })
        } else {
            used_blocks == 0
        };
        if uninit && layout.group != g.group_count - 1 {
            flags |= bg_flags::BLOCK_UNINIT;
        }
    }

    let mut desc = GroupDesc {
        block_bitmap: layout.block_bitmap,
        inode_bitmap: layout.inode_bitmap,
        inode_table: layout.inode_table,
        free_blocks_count: free_blocks,
        free_inodes_count: free_inodes,
        used_dirs_count: used_dirs,
        flags,
        exclude_bitmap: 0,
        block_bitmap_csum: 0,
        inode_bitmap_csum: 0,
        itable_unused,
        checksum: 0,
    };

    if plan.csum_scheme == GroupDescCsum::Crc32c {
        // The bitmap checksums cover only the meaningful part of each bitmap,
        // not the whole block.
        let bb_len = (g.clusters_per_group as usize).div_ceil(8);
        let ib_len = (g.inodes_per_group as usize).div_ceil(8);
        // `write_bitmaps` skips an uninitialised group's bitmap, checksum
        // and all: mke2fs leaves both fields 0 there (audit, batch 1).
        if flags & bg_flags::BLOCK_UNINIT == 0 {
            desc.block_bitmap_csum = csum::bitmap_csum(plan.csum_seed, &block_bitmap[..bb_len]);
        }
        if flags & bg_flags::INODE_UNINIT == 0 {
            desc.inode_bitmap_csum = csum::bitmap_csum(plan.csum_seed, &inode_bitmap[..ib_len]);
        }
    }

    Ok(GroupState {
        desc,
        block_bitmap,
        inode_bitmap,
    })
}

/// Descriptor blocks held in memory at once while the table is written.
///
/// The table is built and written this many blocks at a time, so memory does
/// not grow with the filesystem (#10): 1 MiB of descriptors at 4 KiB blocks,
/// 16,384 groups' worth with 64-byte descriptors.
const GDT_CHUNK_BLOCKS: u32 = 256;

/// Write the filesystem described by `plan`.
async fn write_filesystem<D: BlockDevice + ?Sized>(dev: &D, plan: &Plan) -> Result<Report> {
    write_filesystem_chunked(dev, plan, GDT_CHUNK_BLOCKS).await
}

/// [`write_filesystem`] with the descriptor chunk size chosen by the caller,
/// so a test can prove the output does not depend on it.
async fn write_filesystem_chunked<D: BlockDevice + ?Sized>(
    dev: &D,
    plan: &Plan,
    chunk_blocks: u32,
) -> Result<Report> {
    let g = &plan.geom;
    let block_size = g.block_size as u64;

    // Block 0 is the boot area. On a 1 KiB filesystem it is a block of its
    // own, zeroed here so no previous filesystem's magic survives to confuse
    // blkid; with larger blocks the superblock shares it, and the zeroes go
    // out with the superblock below. Either way it is written as a whole
    // block — the device is promised nothing smaller than a sector, and a
    // block is never smaller than a sector (#5).
    if block_size == SUPERBLOCK_OFFSET {
        dev.write_zeroes(0, block_size).await?;
    }

    // Groups that keep the classic table: every descriptor block, at the
    // same offset from each copy's start. Under meta_bg, only the groups
    // before `first_meta_bg`; a meta block group's own block goes to that
    // group's three holders instead, found as each block is written.
    let classic_copies: Vec<u64> = (0..g.group_count)
        .filter(|&group| !g.meta_bg || g.meta_bg_of(group) < g.first_meta_bg)
        .filter_map(|group| g.desc_block_location(group))
        .collect();

    // Group 0's reserved GDT blocks are the resize inode's indirect blocks
    // and list every backup copy; in a backup group they are reserved space
    // and nothing more, so `mke2fs` writes the superblock and descriptors
    // there and stops. On a 1 TiB filesystem that is eighteen copies of 1024
    // blocks — 72 MiB of zeros written for no reader.
    if g.reserved_gdt_blocks > 0 && !plan.zeroed_medium {
        if let Some(&primary) = classic_copies.first() {
            dev.write_zeroes(
                (primary + g.desc_blocks as u64) * block_size,
                g.reserved_gdt_blocks as u64 * block_size,
            )
            .await?;
        }
    }

    // The table is walked a chunk of descriptor blocks at a time. Each group
    // in the chunk has its bitmaps built, written and dropped, and leaves
    // only its descriptor behind; the finished chunk then goes to every copy.
    // Nothing is held per group for the whole format: a 1 PiB filesystem has
    // 8.4 million groups, and 8 KiB of bitmaps each was 64 GiB (#10).
    let concurrency = plan.concurrency();
    let dpb = g.desc_per_block();
    let desc_size = g.desc_size as usize;
    let chunk_blocks = chunk_blocks.max(1);
    let mut free_blocks_count = 0u64;
    let mut free_inodes_count = 0u32;

    let mut first_block = 0u32;
    while first_block < g.desc_blocks {
        let blocks = chunk_blocks.min(g.desc_blocks - first_block);
        let first_group = first_block * dpb;
        let end_group = ((first_block + blocks) * dpb).min(g.group_count);
        let mut table = vec![0u8; blocks as usize * g.block_size as usize];

        let mut pending = FuturesUnordered::new();
        let mut groups = first_group..end_group;
        loop {
            while pending.len() < concurrency {
                match groups.next() {
                    Some(group) => pending.push(write_group(dev, plan, group)),
                    None => break,
                }
            }
            let Some(result) = pending.next().await else { break };
            let (group, desc) = result?;
            // Descriptors count clusters; the superblock counts blocks.
            free_blocks_count += (desc.free_blocks_count as u64) << g.cluster_bits();
            free_inodes_count += desc.free_inodes_count;
            let at = (group - first_group) as usize * desc_size;
            desc.encode_with_csum(
                &mut table[at..at + desc_size],
                desc_size,
                plan.csum_scheme,
                plan.csum_seed,
                &plan.uuid,
                group,
            );
        }

        // Every classic copy of these descriptor blocks: under meta_bg only
        // the blocks before `first_meta_bg` are classic (#37).
        let classic_end = if g.meta_bg { g.old_desc_blocks() } else { g.desc_blocks };
        if first_block < classic_end {
            let n = blocks.min(classic_end - first_block) as usize * g.block_size as usize;
            for &copy in &classic_copies {
                dev.write_at((copy + first_block as u64) * block_size, &table[..n])
                    .await?;
            }
        }
        if g.meta_bg {
            for i in 0..blocks {
                let meta = first_block + i;
                if meta < g.first_meta_bg {
                    continue;
                }
                let one = &table[i as usize * g.block_size as usize..][..g.block_size as usize];
                let base = meta * g.meta_bg_size();
                for group in [base, base + 1, base + g.meta_bg_size() - 1] {
                    if group >= g.group_count {
                        continue;
                    }
                    if let Some(at) = g.desc_block_location(group) {
                        dev.write_at(at * block_size, one).await?;
                    }
                }
            }
        }

        first_block += blocks;
    }

    let superblk = build_superblock(plan, free_blocks_count, free_inodes_count);

    // Content the filesystem needs before it is coherent: the root directory,
    // lost+found, the resize inode's indirect block, the journal, and the
    // inodes that point at all of them.
    write_root_and_lost_found(dev, plan).await?;
    if let Some(start) = plan.journal_start {
        write_journal(dev, plan, start).await?;
    }
    if plan.resize_dind.is_some() {
        write_resize_inode_blocks(dev, plan).await?;
    }
    if plan.orphan_inode.is_some() {
        write_orphan_file(dev, plan).await?;
    }
    if let Some(block) = plan.mmp_block {
        // Clean: nobody holds a filesystem that has just been created.
        let mmp = crate::mmp::Mmp {
            seq: crate::mmp::SEQ_CLEAN,
            time: plan.mkfs_time,
            nodename: String::new(),
            bdevname: String::new(),
            check_interval: plan.mmp_update_interval,
        };
        let buf = mmp.encode(
            g.block_size as usize,
            plan.csum_scheme == GroupDescCsum::Crc32c,
            plan.csum_seed,
        );
        dev.write_at(block * block_size, &buf).await?;
    }
    write_reserved_inodes(dev, plan).await?;

    // The primary superblock last: until it lands, a torn format is not a
    // filesystem at all, which is the failure mode to prefer.
    let (block, buf) = primary_superblock_block(&superblk.encode(), g.block_size);
    dev.write_at(block * block_size, &buf).await?;
    // Backups carry their own group number, and sit at the start of their
    // group's first block with nothing after them in it.
    let mut backup = superblk.clone();
    for group in 1..g.group_count {
        if !g.has_super(group) {
            continue;
        }
        backup.block_group_nr = group as u16;
        let buf = superblock_at_block_start(&backup.encode(), g.block_size);
        dev.write_at(g.group_first_block(group) * block_size, &buf).await?;
    }

    dev.flush().await?;

    Ok(Report {
        blocks_count: g.blocks_count,
        block_size: g.block_size,
        inodes_count: g.inodes_count,
        free_blocks_count,
        free_inodes_count,
        group_count: g.group_count,
        uuid: plan.uuid,
        label: plan.label.clone(),
        journal_blocks: plan.journal_blocks,
    })
}

/// The whole block the primary superblock lives in, and its number.
///
/// The superblock is 1024 bytes at byte 1024, but the unit this crate writes
/// is the block: a device is only promised I/O in whole sectors, and a block
/// is never smaller than one. With 1 KiB blocks the superblock *is* block 1;
/// with anything larger it sits inside block 0, the boot area zero around it.
fn primary_superblock_block(sb: &[u8; SUPERBLOCK_LEN], block_size: u32) -> (u64, Vec<u8>) {
    if block_size as u64 == SUPERBLOCK_OFFSET {
        (1, sb.to_vec())
    } else {
        let mut buf = vec![0u8; block_size as usize];
        buf[SUPERBLOCK_OFFSET as usize..][..SUPERBLOCK_LEN].copy_from_slice(sb);
        (0, buf)
    }
}

/// A backup superblock as the whole block it occupies: the copy at the start,
/// the rest of the block zero. The descriptors follow in the next block.
fn superblock_at_block_start(sb: &[u8; SUPERBLOCK_LEN], block_size: u32) -> Vec<u8> {
    let mut buf = vec![0u8; block_size as usize];
    buf[..SUPERBLOCK_LEN].copy_from_slice(sb);
    buf
}

impl Plan {
    fn concurrency(&self) -> usize {
        match self.concurrency {
            Some(n) => n.max(1),
            None => std::thread::available_parallelism()
                .map(|n| n.get() * 2)
                .unwrap_or(8)
                .clamp(1, 64),
        }
    }
}

/// Build one group's bitmaps and descriptor, write the bitmaps and inode
/// table, and hand back the descriptor. The bitmaps are dropped here; the
/// descriptor table is written by the caller, a chunk at a time.
async fn write_group<D: BlockDevice + ?Sized>(
    dev: &D,
    plan: &Plan,
    group: u32,
) -> Result<(u32, GroupDesc)> {
    let g = &plan.geom;
    let block_size = g.block_size as u64;
    let state = build_group(plan, group)?;
    let layout = g.group(group)?;

    // A group whose descriptor says BLOCK_UNINIT or INODE_UNINIT has no
    // authoritative bitmap on disk: the flag says to compute it from the
    // geometry, and the descriptor checksum vouches for the flag. `mke2fs`
    // does not write those bitmaps, and on a 1 TiB filesystem that is 7,653
    // groups out of 8,192 — 62 MiB of blocks nothing will ever read.
    //
    // The bitmaps are still built, because their checksums go in the
    // descriptor either way.
    if state.desc.flags & bg_flags::BLOCK_UNINIT == 0 {
        dev.write_at(layout.block_bitmap * block_size, &state.block_bitmap)
            .await?;
    }
    if state.desc.flags & bg_flags::INODE_UNINIT == 0 {
        dev.write_at(layout.inode_bitmap * block_size, &state.inode_bitmap)
            .await?;
    }

    // Inode tables are zeroed unless the caller asked for lazy initialisation.
    // Group 0 always gets its whole table: the reserved inodes live in it.
    //
    // Lazy initialisation zeroes only the part of the table in use — the
    // inodes before `itable_unused` — as `mke2fs`'s `write_inode_tables`
    // does. That tail is safe to leave as it is only because a descriptor
    // checksum vouches for `itable_unused` (and INODE_UNINIT). Without one
    // (ext2, ext3, ext4 with neither `metadata_csum` nor `uninit_bg`),
    // `itable_unused` is 0, the part in use is the whole table, and lazy
    // initialisation zeroes all of it: a reader has nothing else that says
    // stale inode records on reused storage are not inodes (#45, finding
    // `98c0cd3f8e21`).
    //
    // On a medium that already reads as zeros there is nothing to do either —
    // and unlike lazy initialisation this changes no flag, because the table
    // really is zeroed. It is the difference between "the kernel must zero
    // this later" and "this is already what it needs to be". `mke2fs` takes
    // the same view, which is why it marks every group ITABLE_ZEROED and
    // writes no inode table at all.
    let zero_blocks = if plan.zeroed_medium {
        0
    } else if plan.lazy_itable && group != 0 {
        let in_use = (g.inodes_per_group - state.desc.itable_unused) as u64;
        (in_use * g.inode_size as u64).div_ceil(block_size)
    } else {
        g.itable_blocks_per_group as u64
    };
    if zero_blocks > 0 {
        dev.write_zeroes(layout.inode_table * block_size, zero_blocks * block_size)
            .await?;
    }

    Ok((group, state.desc))
}

/// Build the superblock every copy is made from.
fn build_superblock(plan: &Plan, free_blocks: u64, free_inodes: u32) -> Superblock {
    let g = &plan.geom;
    let mut volume_name = [0u8; 16];
    let label = plan.label.as_bytes();
    let n = label.len().min(16);
    volume_name[..n].copy_from_slice(&label[..n]);

    let inode_size = g.inode_size;
    let extra_isize = if inode_size > superblock::GOOD_OLD_INODE_SIZE {
        32
    } else {
        0
    };

    Superblock {
        inodes_count: g.inodes_count,
        blocks_count: g.blocks_count,
        r_blocks_count: g.r_blocks_count,
        free_blocks_count: free_blocks,
        free_inodes_count: free_inodes,
        first_data_block: g.first_data_block,
        log_block_size: g.log_block_size,
        log_cluster_size: g.log_cluster_size,
        blocks_per_group: g.blocks_per_group,
        clusters_per_group: g.clusters_per_group,
        inodes_per_group: g.inodes_per_group,
        mtime: 0,
        wtime: plan.mkfs_time,
        mnt_count: 0,
        max_mnt_count: -1,
        state: superblock::state::VALID_FS,
        errors: superblock::errors::CONTINUE,
        minor_rev_level: 0,
        lastcheck: plan.mkfs_time,
        checkinterval: 0,
        creator_os: 0,
        rev_level: superblock::DYNAMIC_REV,
        def_resuid: plan.resuid,
        def_resgid: plan.resgid,
        first_ino: superblock::GOOD_OLD_FIRST_INO,
        inode_size,
        block_group_nr: 0,
        feature_compat: g.features.compat,
        feature_incompat: g.features.incompat,
        feature_ro_compat: g.features.ro_compat | needs_large_file(g, plan),
        uuid: plan.uuid,
        volume_name,
        last_mounted: [0; 64],
        algorithm_usage_bitmap: 0,
        prealloc_blocks: 0,
        prealloc_dir_blocks: 0,
        reserved_gdt_blocks: g.reserved_gdt_blocks,
        journal_uuid: [0; 16],
        journal_inum: if plan.journal_blocks > 0 {
            ino::JOURNAL
        } else {
            0
        },
        journal_dev: 0,
        last_orphan: 0,
        hash_seed: plan.hash_seed,
        def_hash_version: superblock::hash::HALF_MD4,
        jnl_backup_type: if plan.journal_blocks > 0 {
            superblock::JNL_BACKUP_BLOCKS
        } else {
            0
        },
        desc_size: if g
            .features
            .incompat
            .contains(IncompatFeatures::SIXTY_FOUR_BIT)
        {
            g.desc_size
        } else {
            0
        },
        default_mount_opts: crate::params::DEFAULT_MNTOPTS,
        first_meta_bg: g.first_meta_bg,
        mkfs_time: plan.mkfs_time,
        jnl_blocks: plan.jnl_blocks_backup(),
        min_extra_isize: extra_isize,
        want_extra_isize: extra_isize,
        flags: superblock::flags::SIGNED_HASH,
        raid_stride: 0,
        mmp_update_interval: plan.mmp_update_interval,
        mmp_block: plan.mmp_block.unwrap_or(0),
        raid_stripe_width: 0,
        log_groups_per_flex: g.log_groups_per_flex,
        checksum_type: if plan.csum_scheme == GroupDescCsum::Crc32c {
            csum::CRC32C_CHKSUM_TYPE
        } else {
            0
        },
        encryption_level: 0,
        kbytes_written: 0,
        snapshot_inum: 0,
        snapshot_id: 0,
        snapshot_r_blocks_count: 0,
        snapshot_list: 0,
        error_count: 0,
        first_error_time: 0,
        first_error_ino: 0,
        first_error_block: 0,
        first_error_func: [0; 32],
        first_error_line: 0,
        last_error_time: 0,
        last_error_ino: 0,
        last_error_line: 0,
        last_error_block: 0,
        last_error_func: [0; 32],
        first_error_errcode: 0,
        last_error_errcode: 0,
        mount_opts: [0; 64],
        usr_quota_inum: 0,
        grp_quota_inum: 0,
        overhead_clusters: plan.overhead_clusters,
        backup_bgs: g.backup_bgs(),
        encrypt_algos: [0; 4],
        encrypt_pw_salt: [0; 16],
        // mke2fs leaves s_lpf_ino at zero; e2fsck finds lost+found by name.
        lpf_ino: 0,
        prj_quota_inum: 0,
        checksum_seed: if g.features.incompat.contains(IncompatFeatures::CSUM_SEED) {
            plan.csum_seed
        } else {
            0
        },
        encoding: 0,
        encoding_flags: 0,
        orphan_file_inum: plan.orphan_inode.unwrap_or(0),
        checksum: 0,
    }
}

/// Write the root directory block and `lost+found`'s blocks.
async fn write_root_and_lost_found<D: BlockDevice + ?Sized>(dev: &D, plan: &Plan) -> Result<()> {
    let g = &plan.geom;
    let block_size = g.block_size as usize;
    let with_tail = plan.csum_scheme == GroupDescCsum::Crc32c;
    let filetype = g.features.incompat.contains(IncompatFeatures::FILETYPE);
    let ft = |t: u8| if filetype { t } else { file_type::UNKNOWN };

    // Root: ".", "..", "lost+found".
    let root_entries = vec![
        DirEntry::new(ino::ROOT, b".", ft(file_type::DIR))?,
        DirEntry::new(ino::ROOT, b"..", ft(file_type::DIR))?,
        DirEntry::new(
            superblock::GOOD_OLD_FIRST_INO,
            b"lost+found",
            ft(file_type::DIR),
        )?,
    ];
    let mut root = dirent::build_block(&root_entries, block_size, with_tail)?;
    if with_tail {
        let c = csum::dirent_csum(
            plan.csum_seed,
            ino::ROOT,
            0,
            &root[..block_size - dirent::TAIL_LEN],
        );
        dirent::set_block_csum(&mut root, c);
    }
    dev.write_at(plan.root_block * g.block_size as u64, &root)
        .await?;

    // lost+found: "." and ".." in the first block, the rest empty but linked
    // into the directory so it is a valid, if empty, directory.
    let lpf_ino = superblock::GOOD_OLD_FIRST_INO;
    let lpf_entries = vec![
        DirEntry::new(lpf_ino, b".", ft(file_type::DIR))?,
        DirEntry::new(ino::ROOT, b"..", ft(file_type::DIR))?,
    ];
    let mut first = dirent::build_block(&lpf_entries, block_size, with_tail)?;
    if with_tail {
        let c = csum::dirent_csum(
            plan.csum_seed,
            lpf_ino,
            0,
            &first[..block_size - dirent::TAIL_LEN],
        );
        dirent::set_block_csum(&mut first, c);
    }
    dev.write_at(plan.lost_found_start * g.block_size as u64, &first)
        .await?;

    // Every further block of lost+found is one empty entry spanning the block.
    for i in 1..plan.lost_found_blocks as u64 {
        let mut empty = vec![0u8; block_size];
        let limit = block_size - if with_tail { dirent::TAIL_LEN } else { 0 };
        put_u32(&mut empty, 0, 0);
        empty[4..6].copy_from_slice(&(limit as u16).to_le_bytes());
        if with_tail {
            dirent::write_tail_header(&mut empty[limit..limit + dirent::TAIL_LEN]);
            let c = csum::dirent_csum(plan.csum_seed, lpf_ino, 0, &empty[..limit]);
            dirent::set_block_csum(&mut empty, c);
        }
        dev.write_at((plan.lost_found_start + i) * g.block_size as u64, &empty)
            .await?;
    }

    Ok(())
}

/// Write the journal's superblock and zero the rest of it.
async fn write_journal<D: BlockDevice + ?Sized>(dev: &D, plan: &Plan, start: u64) -> Result<()> {
    let g = &plan.geom;
    let block_size = g.block_size as u64;
    let jsb = JournalSuperblock::new(g.block_size, plan.journal_blocks, plan.uuid);
    let buf = jsb.encode_with_fc_blocks(g.block_size as usize, plan.journal_fc_blocks);
    dev.write_at(start * block_size, &buf).await?;

    // The rest of the journal must be zero: a stale block with a plausible
    // magic would be replayed as a transaction. The journal need not be one
    // run, so every run is cleared — unless the medium is already zero, in
    // which case there is no stale block to find.
    for (i, run) in plan.journal_runs.iter().enumerate().filter(|_| !plan.zeroed_medium) {
        let (from, len) = if i == 0 {
            (run.start + 1, run.len - 1)
        } else {
            (run.start, run.len)
        };
        if len > 0 {
            dev.write_zeroes(from * block_size, len * block_size).await?;
        }
    }

    // The extent leaf, when the journal needed more extents than fit inline.
    //
    // This block is an extent tree node like any other, so with metadata_csum
    // it carries a tail holding its checksum — the tail costs an entry's worth
    // of room, so `max` has to know about it too, and it goes at
    // `EXT4_EXTENT_TAIL_OFFSET`, after the last entry `max` counts, which is
    // the end of the block only at 1 KiB and 4 KiB. Getting any of it wrong
    // leaves a journal that `e2fsck` cannot read at all.
    if let Some(leaf) = plan.journal_extent_leaf {
        let with_tail = plan.csum_scheme != GroupDescCsum::None;
        let mut buf = journal_extent_leaf_block(&plan.journal_extents, g.block_size, with_tail);
        if with_tail {
            let max = extent::ExtentHeader::max_entries(g.block_size as usize, true);
            let at = extent::tail_offset(max);
            let crc = csum::extent_block_csum(plan.csum_seed, ino::JOURNAL, 0, &buf[..at]);
            put_u32(&mut buf, at, crc);
        }
        dev.write_at(leaf * block_size, &buf).await?;
    }

    // Indirect blocks mapping the journal, on a filesystem without extents.
    for (block, entries) in &plan.journal_indirect.blocks {
        let mut buf = vec![0u8; g.block_size as usize];
        for (i, entry) in entries.iter().enumerate() {
            put_u32(&mut buf, i * 4, *entry);
        }
        dev.write_at(block * block_size, &buf).await?;
    }

    Ok(())
}

/// Groups carrying a superblock backup, excluding group 0.
///
/// `ext2fs_list_backups()` — group 1, then every power of 3, 5 and 7; under
/// `sparse_super2` the groups in `s_backup_bgs` (#23).
fn backup_groups(geom: &Geometry) -> impl Iterator<Item = u32> + '_ {
    (1..geom.group_count).filter(move |&g| geom.has_super(g))
}

/// Blocks the resize inode owns: its double indirect block, the primary
/// reserved GDT blocks it points at, and every backup copy those list.
fn resize_inode_blocks(geom: &Geometry) -> u64 {
    let backups = backup_groups(geom).count() as u64;
    1 + geom.reserved_gdt_blocks as u64 * (1 + backups)
}

/// Write the resize inode's double indirect block and the reserved group
/// descriptor blocks it indexes.
///
/// `ext2fs_create_resize_inode()` in `lib/ext2fs/res_gdt.c`. The reserved GDT
/// blocks are not padding: each one doubles as an indirect block listing where
/// its own backup copies live, which is how a later resize finds room to grow
/// the descriptor table. Zeroing them — the obvious reading — leaves e2fsck
/// with an unreachable resize inode and "Resize inode not valid".
async fn write_resize_inode_blocks<D: BlockDevice + ?Sized>(dev: &D, plan: &Plan) -> Result<()> {
    let g = &plan.geom;
    let Some(dind) = plan.resize_dind else {
        return Ok(());
    };
    let block_size = g.block_size as u64;
    let addr_per_block = (g.block_size / 4) as usize;

    // The superblock sits in block 1 on a 1 KiB filesystem, block 0 otherwise.
    let sb_blk = if g.block_size == 1024 {
        1
    } else {
        g.first_data_block as u64
    };

    let mut dindir = vec![0u8; g.block_size as usize];
    let backups: Vec<u32> = backup_groups(g).collect();

    for rsv_off in 0..g.reserved_gdt_blocks as u64 {
        let gdt_off = ((g.desc_blocks as u64 + rsv_off) % addr_per_block as u64) as usize;
        let gdt_blk = sb_blk + 1 + g.desc_blocks as u64 + rsv_off;
        put_u32(&mut dindir, gdt_off * 4, gdt_blk as u32);

        // Each reserved GDT block lists the same block in every group that
        // carries a superblock backup.
        let mut gdt_buf = vec![0u8; g.block_size as usize];
        for (i, &grp) in backups.iter().enumerate() {
            if i >= addr_per_block {
                break;
            }
            let backup = gdt_blk + grp as u64 * g.blocks_per_group as u64;
            put_u32(&mut gdt_buf, i * 4, backup as u32);
        }
        dev.write_at(gdt_blk * block_size, &gdt_buf).await?;
    }

    dev.write_at(dind * block_size, &dindir).await?;
    Ok(())
}

/// Write the orphan file's blocks, and its extent leaf or indirect blocks.
///
/// Every block is empty slots plus an `ext4_orphan_block_tail` carrying the
/// magic and, on a checksummed filesystem, a checksum bound to the inode, its
/// generation and the block's own number.
async fn write_orphan_file<D: BlockDevice + ?Sized>(dev: &D, plan: &Plan) -> Result<()> {
    let g = &plan.geom;
    let Some(inum) = plan.orphan_inode else {
        return Ok(());
    };
    let block_size = g.block_size as u64;
    let metadata_csum = plan.csum_scheme == GroupDescCsum::Crc32c;

    for run in &plan.orphan_runs {
        for block in run.start..run.start + run.len {
            let buf = orphan_block(
                g.block_size,
                plan.csum_seed,
                inum,
                0,
                block,
                metadata_csum,
            );
            dev.write_at(block * block_size, &buf).await?;
        }
    }

    if let Some(leaf) = plan.orphan_extent_leaf {
        let extents: Vec<Extent> = plan
            .orphan_runs
            .iter()
            .scan(0u32, |logical, run| {
                let e = Extent {
                    block: *logical,
                    len: run.len as u16,
                    start: run.start,
                };
                *logical += run.len as u32;
                Some(e)
            })
            .collect();
        let buf = journal_extent_leaf_block(&extents, g.block_size, false);
        dev.write_at(leaf * block_size, &buf).await?;
    }

    for (block, entries) in &plan.orphan_indirect.blocks {
        let mut buf = vec![0u8; g.block_size as usize];
        for (i, entry) in entries.iter().enumerate() {
            put_u32(&mut buf, i * 4, *entry);
        }
        dev.write_at(block * block_size, &buf).await?;
    }

    Ok(())
}

/// Write inodes 1 through 11 into group 0's inode table.
async fn write_reserved_inodes<D: BlockDevice + ?Sized>(dev: &D, plan: &Plan) -> Result<()> {
    let g = &plan.geom;
    let block_size = g.block_size as u64;
    let inode_size = g.inode_size as usize;
    let layout = g.group(0)?;
    let metadata_csum = plan.csum_scheme == GroupDescCsum::Crc32c;
    let extents = g.features.incompat.contains(IncompatFeatures::EXTENTS);
    let extra_isize = if g.inode_size > superblock::GOOD_OLD_INODE_SIZE {
        32
    } else {
        0
    };

    let sectors_per_block = block_size / 512;
    // `i_blocks` counts whole clusters under bigalloc, as
    // `ext2fs_iblk_add_blocks` adds a cluster's sectors for each allocation
    // (#12): `mke2fs -O bigalloc` gives a one-block root directory 128
    // sectors with 64 KiB clusters. Without bigalloc a cluster is a block.
    let ratio = g.cluster_ratio();
    let sectors_per_cluster = sectors_per_block * ratio;
    let clusters = |runs: &[Run]| -> u64 { runs.iter().map(|r| r.len.div_ceil(ratio)).sum() };

    // The inodes are gathered into the inode-table blocks they occupy and
    // each block goes out whole. The table was zeroed (or the medium reads as
    // zero), so a block built from zeros plus its inodes is exactly what the
    // device must hold — and a whole block is the one write every device
    // accepts, where a lone 256-byte inode is not (#5).
    let mut blocks: std::collections::BTreeMap<u64, Vec<u8>> = std::collections::BTreeMap::new();
    let mut write = |inum: u32, inode: &Inode| {
        let encoded = inode.encode_with_csum(inode_size, metadata_csum, plan.csum_seed, inum);
        let byte = (inum - 1) as u64 * inode_size as u64;
        let block = layout.inode_table + byte / block_size;
        let offset = (byte % block_size) as usize;
        blocks
            .entry(block)
            .or_insert_with(|| vec![0u8; block_size as usize])[offset..offset + inode_size]
            .copy_from_slice(&encoded);
    };

    // Inode 1, bad blocks: present and in use, but empty. `ext2fs_update_
    // bb_inode` stamps three times on a zeroed inode and writes it with
    // `ext2fs_write_inode`, which leaves `i_extra_isize` 0 (golden images).
    let mut bad = Inode::new(inode_size, 0);
    bad.atime = plan.mkfs_time as u32;
    bad.ctime = plan.mkfs_time as u32;
    bad.mtime = plan.mkfs_time as u32;
    write(ino::BAD, &bad);

    // Inode 2, the root directory.
    let mut root = Inode::new(inode_size, extra_isize);
    root.mode = mode::IFDIR | 0o755;
    root.links_count = 3; // ".", "..", and lost+found's ".."
    root.size = block_size;
    root.blocks = sectors_per_cluster;
    root.atime = plan.mkfs_time as u32;
    root.ctime = plan.mkfs_time as u32;
    root.mtime = plan.mkfs_time as u32;
    root.crtime = plan.mkfs_time as u32;
    set_single_block(&mut root, plan.root_block, extents);
    write(ino::ROOT, &root);

    // Inodes 3 to 6 and 9, 10: reserved and zeroed, as mke2fs's
    // `write_reserved_inodes` writes them: `i_extra_isize` 0 too.
    for inum in [
        ino::USR_QUOTA,
        ino::GRP_QUOTA,
        ino::BOOT_LOADER,
        ino::UNDEL_DIR,
        ino::EXCLUDE,
        ino::REPLICA,
    ] {
        let empty = Inode::new(inode_size, 0);
        write(inum, &empty);
    }

    // Inode 7, the resize inode: its double-indirect block reaches the
    // reserved group descriptor blocks so the filesystem can grow later.
    // Without the feature it is never created and stays zeroed. With it,
    // `ext2fs_create_resize_inode` sets `i_ctime` and
    // `ext2fs_write_new_inode` the other three times and `i_extra_isize`.
    let mut resize = Inode::new(inode_size, 0);
    if let Some(dind) = plan.resize_dind {
        resize = Inode::new(inode_size, extra_isize);
        resize.mode = mode::IFREG | 0o600;
        resize.links_count = 1;
        resize.atime = plan.mkfs_time as u32;
        resize.mtime = plan.mkfs_time as u32;
        resize.crtime = plan.mkfs_time as u32;
        resize.blocks = resize_inode_blocks(g) * sectors_per_cluster;
        // The size is what a file reaching through one double indirect block
        // could address, not what it actually uses.
        let apb = (g.block_size / 4) as u64;
        resize.size =
            (apb * apb + apb + crate::structs::inode::NDIR_BLOCKS as u64) * block_size;
        resize.ctime = plan.mkfs_time as u32;
        let mut pointers = [0u32; crate::structs::inode::N_BLOCKS];
        pointers[crate::structs::inode::NDIR_BLOCKS + 1] = dind as u32;
        resize.set_block_pointers(&pointers);
    }
    write(ino::RESIZE, &resize);

    // Inode 8, the journal.
    // Zeroed without a journal; created through `ext2fs_write_new_inode`
    // (all four times, `i_extra_isize`) with one.
    let mut journal_inode = Inode::new(inode_size, 0);
    if let Some(start) = plan.journal_start {
        journal_inode = Inode::new(inode_size, extra_isize);
        journal_inode.crtime = plan.mkfs_time as u32;
        journal_inode.mode = mode::IFREG | 0o600;
        journal_inode.links_count = 1;
        let _ = start;
        journal_inode.size = plan.journal_blocks as u64 * block_size;
        // Extent leaves and indirect blocks are the inode's own blocks too, so
        // they count against i_blocks alongside the journal's data blocks.
        journal_inode.blocks = if extents {
            (clusters(&plan.journal_runs) + plan.journal_extent_leaf.is_some() as u64)
                * sectors_per_cluster
        } else {
            (plan.journal_blocks as u64 + plan.journal_indirect.overhead()) * sectors_per_block
        };
        journal_inode.atime = plan.mkfs_time as u32;
        journal_inode.ctime = plan.mkfs_time as u32;
        journal_inode.mtime = plan.mkfs_time as u32;
        if extents {
            journal_inode.flags |= iflags::EXTENTS;
        }
        journal_inode.block = plan.journal_i_block;
    }
    write(ino::JOURNAL, &journal_inode);

    // Inode 11, lost+found.
    let mut lpf = Inode::new(inode_size, extra_isize);
    lpf.mode = mode::IFDIR | 0o700;
    lpf.links_count = 2; // "." and root's entry
    lpf.size = plan.lost_found_blocks as u64 * block_size;
    lpf.blocks = (plan.lost_found_blocks as u64).div_ceil(ratio) * sectors_per_cluster;
    lpf.atime = plan.mkfs_time as u32;
    lpf.ctime = plan.mkfs_time as u32;
    lpf.mtime = plan.mkfs_time as u32;
    lpf.crtime = plan.mkfs_time as u32;
    set_run(
        &mut lpf,
        plan.lost_found_start,
        plan.lost_found_blocks,
        extents,
    )?;
    write(superblock::GOOD_OLD_FIRST_INO, &lpf);

    // Inode 12, the orphan file: a plain regular file, unreferenced by any
    // directory, found through s_orphan_file_inum alone.
    if let Some(orphan_ino) = plan.orphan_inode {
        let blocks: u64 = plan.orphan_runs.iter().map(|r| r.len).sum();
        let mut orphan = Inode::new(inode_size, extra_isize);
        orphan.mode = mode::IFREG | 0o600;
        orphan.links_count = 1;
        orphan.size = blocks * block_size;
        orphan.blocks = if extents {
            (clusters(&plan.orphan_runs) + plan.orphan_extent_leaf.is_some() as u64)
                * sectors_per_cluster
        } else {
            (blocks + plan.orphan_indirect.overhead()) * sectors_per_block
        };
        orphan.atime = plan.mkfs_time as u32;
        orphan.ctime = plan.mkfs_time as u32;
        orphan.mtime = plan.mkfs_time as u32;
        orphan.crtime = plan.mkfs_time as u32;
        if extents {
            orphan.flags |= iflags::EXTENTS;
        }
        orphan.block = plan.orphan_i_block;
        write(orphan_ino, &orphan);
    }

    for (block, buf) in blocks {
        dev.write_at(block * block_size, &buf).await?;
    }
    Ok(())
}

/// Point an inode at a single block, through an extent tree or a direct
/// pointer depending on the filesystem's features.
fn set_single_block(inode: &mut Inode, block: u64, extents: bool) {
    if extents {
        inode.flags |= iflags::EXTENTS;
        let tree = extent::build_inline(&[Extent {
            block: 0,
            len: 1,
            start: block,
        }])
        .expect("one extent always fits inline");
        inode.block = tree;
    } else {
        let mut pointers = [0u32; crate::structs::inode::N_BLOCKS];
        pointers[0] = block as u32;
        inode.set_block_pointers(&pointers);
    }
}

/// Point an inode at a contiguous run of blocks.
fn set_run(inode: &mut Inode, start: u64, len: u32, extents: bool) -> Result<()> {
    if extents {
        inode.flags |= iflags::EXTENTS;
        // A run longer than one extent's maximum is split; at the sizes a
        // format produces, four extents inline are always enough.
        let mut list = Vec::new();
        let mut done = 0u32;
        while done < len {
            let chunk = (len - done).min(extent::INIT_MAX_LEN);
            list.push(Extent {
                block: done,
                len: chunk as u16,
                start: start + done as u64,
            });
            done += chunk;
        }
        inode.block = extent::build_inline(&list)?;
        Ok(())
    } else {
        let mut pointers = [0u32; crate::structs::inode::N_BLOCKS];
        if len as usize > crate::structs::inode::NDIR_BLOCKS {
            return Err(Error::invalid(format!(
                "a {len}-block run needs indirect blocks, which this path does not build"
            )));
        }
        for (i, pointer) in pointers.iter_mut().take(len as usize).enumerate() {
            *pointer = (start + i as u64) as u32;
        }
        inode.set_block_pointers(&pointers);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use crate::structs::superblock::SUPERBLOCK_LEN;
    use crate::device::MemDevice;
    use crate::params::{Params, Profile};

    const MIB: u64 = 1024 * 1024;

    fn fixed_params(profile: Profile) -> Params {
        Params::new(profile)
            .uuid(*b"0123456789abcdef")
            .mkfs_time(1_700_000_000)
    }

    /// #88: with `resize_inode` and no reserved descriptor blocks, inode 7
    /// still owns its one double indirect block, empty and in use.
    #[tokio::test]
    async fn a_filesystem_with_no_reserved_descriptors_has_a_resize_inode() {
        for mib in [1, 4] {
            let dev = MemDevice::new(mib * MIB);
            dev.write_at(0, &vec![0xa5u8; (mib * MIB) as usize]).await.unwrap();
            format(&dev, &fixed_params(Profile::Ext4).block_size(4096)).await.unwrap();
            let fs = crate::fs::Filesystem::open(&dev).await.unwrap();
            let sb = fs.superblock();
            assert!(sb.feature_compat.contains(CompatFeatures::RESIZE_INODE));
            assert_eq!(sb.reserved_gdt_blocks, 0, "{mib} MiB");
            let inode = fs.read_inode(ino::RESIZE).await.unwrap();
            assert_eq!((inode.links_count, inode.blocks), (1, 8), "{mib} MiB");
            let pointers = inode.block_pointers();
            let dind = pointers[crate::structs::inode::NDIR_BLOCKS + 1] as u64;
            assert_eq!(pointers.iter().filter(|&&p| p != 0).count(), 1);
            assert!(fs.read_block(dind).await.unwrap().iter().all(|&b| b == 0));
            let bitmap = fs.read_block_bitmap(0).await.unwrap();
            assert_ne!(bitmap[dind as usize / 8] & (1 << (dind % 8)), 0, "{mib} MiB");
            let options = crate::fsck::FsckOptions::check_only().force(true);
            let report = crate::fsck::check(&dev, &options).await.unwrap();
            assert!(report.is_clean(), "{mib} MiB: {:?}", report.problems);
        }
    }

    #[tokio::test]
    async fn formats_a_readable_filesystem() {
        let dev = MemDevice::new(64 * MIB);
        let report = format(&dev, &fixed_params(Profile::Ext4).no_journal())
            .await
            .unwrap();

        assert_eq!(report.blocks_count, 65536);
        assert_eq!(report.inodes_count, 16384);
        assert_eq!(report.free_inodes_count, 16384 - 11);

        let mut buf = [0u8; SUPERBLOCK_LEN];
        dev.read_at(SUPERBLOCK_OFFSET, &mut buf).await.unwrap();
        let sb = Superblock::decode(&buf).unwrap();

        assert_eq!(sb.blocks_count, 65536);
        assert_eq!(sb.inodes_count, 16384);
        assert_eq!(sb.block_size(), 1024);
        assert_eq!(sb.first_data_block, 1);
        assert!(sb.verify_checksum(&buf));
        assert_eq!(sb.uuid_string(), "30313233-3435-3637-3839-616263646566");
    }

    /// #10: the descriptor table is built and written a chunk at a time, and
    /// the image must not depend on the chunk size. Many small groups give a
    /// table of several blocks, so one-block chunks split it at every
    /// boundary: classic layout (group 0 and every backup), meta_bg (each
    /// block to its own three groups), and ext2 without flex_bg.
    #[tokio::test]
    async fn the_descriptor_chunk_size_does_not_change_the_image() {
        const SIZE: u64 = 64 * MIB;
        let base = |profile: Profile| Params {
            block_size: Some(1024),
            blocks_per_group: Some(1024),
            hash_seed: Some(*b"fedcba9876543210"),
            ..fixed_params(profile)
        };
        let cases = [
            ("ext4", base(Profile::Ext4), false),
            ("ext4 meta_bg", base(Profile::Ext4).features("meta_bg"), true),
            ("ext2", base(Profile::Ext2), false),
        ];
        for (name, params, meta_bg) in cases {
            let plan = plan(SIZE, &params).unwrap();
            assert!(plan.geom.desc_blocks >= 2, "{name}: needs a multi-block table");
            assert_eq!(plan.geom.meta_bg, meta_bg, "{name}: the layout under test");

            let whole = MemDevice::new(SIZE);
            let report = write_filesystem_chunked(&whole, &plan, GDT_CHUNK_BLOCKS)
                .await
                .unwrap();
            let expected = whole.to_vec();
            for chunk in [1, 3] {
                let dev = MemDevice::new(SIZE);
                let again = write_filesystem_chunked(&dev, &plan, chunk).await.unwrap();
                assert_eq!(again, report, "{name}, chunk {chunk}");
                assert!(dev.to_vec() == expected, "{name}: chunk {chunk} wrote a different image");
            }
        }
    }

    /// `Params::concurrency` bounds the groups in flight, and a bound of one
    /// still formats the same filesystem.
    #[tokio::test]
    async fn params_concurrency_is_honoured() {
        let params = Params {
            hash_seed: Some(*b"fedcba9876543210"),
            ..fixed_params(Profile::Ext4).no_journal()
        };
        assert_eq!(plan(16 * MIB, &params.clone().concurrency(3)).unwrap().concurrency(), 3);
        assert_eq!(plan(16 * MIB, &params.clone().concurrency(0)).unwrap().concurrency(), 1);

        let serial = MemDevice::new(16 * MIB);
        let parallel = MemDevice::new(16 * MIB);
        format(&serial, &params.clone().concurrency(1)).await.unwrap();
        format(&parallel, &params).await.unwrap();
        assert!(serial.to_vec() == parallel.to_vec());
    }

    /// `ext2fs_default_orphan_file_blocks` in each release (#28): 1.47.3's
    /// 4096th of the filesystem capped at 512, 1.47.4's block-size share and
    /// its two-block default past 2Mi blocks; both rounded to clusters.
    #[test]
    fn orphan_file_sizes_follow_each_release() {
        use crate::params::E2fsprogs::{V1_47_3, V1_47_4};
        let k = 1024u64;
        for (blocks, bs, ratio, old, new) in [
            (65_536, 1024, 1, 32, 32),
            (262_144, 1024, 1, 64, 256),
            (262_144, 4096, 1, 64, 64),
            (1_048_575, 2048, 1, 255, 511),
            (2 * k * k, 4096, 1, 512, 2),
            (16 * k * k, 1024, 1, 512, 2),
            (786_432, 4096, 256, 256, 256),
            (2 * k * k, 4096, 16, 512, 16),
            (100_000, 4096, 64, 64, 64),
            // 64 MiB clusters: rounded to one cluster, then 1.47.4 caps it.
            (4 * k * k, 4096, 16_384, 16_384, 2048),
        ] {
            assert_eq!(default_orphan_file_blocks(blocks, bs, ratio, V1_47_3), old, "{blocks}@{bs}/{ratio}");
            assert_eq!(default_orphan_file_blocks(blocks, bs, ratio, V1_47_4), new, "{blocks}@{bs}/{ratio}");
        }
    }

    #[tokio::test]
    async fn group_zero_accounting_matches_the_golden_reference() {
        // tests/golden/ext4-64m-nojournal.dump, Group 0:
        //   "3808 free blocks, 2037 free inodes, 2 directories, 2037 unused"
        let params = fixed_params(Profile::Ext4).no_journal();
        let plan = plan(64 * MIB, &params).unwrap();
        let state = build_group(&plan, 0).unwrap();

        assert_eq!(state.desc.free_blocks_count, 3808);
        assert_eq!(state.desc.free_inodes_count, 2037);
        assert_eq!(state.desc.used_dirs_count, 2);
        assert_eq!(state.desc.itable_unused, 2037);
    }

    #[tokio::test]
    async fn a_label_and_uuid_survive_the_round_trip() {
        let dev = MemDevice::new(16 * MIB);
        let params = fixed_params(Profile::Ext4).no_journal().label("scratch");
        format(&dev, &params).await.unwrap();

        let mut buf = [0u8; SUPERBLOCK_LEN];
        dev.read_at(SUPERBLOCK_OFFSET, &mut buf).await.unwrap();
        let sb = Superblock::decode(&buf).unwrap();
        assert_eq!(sb.label(), "scratch");
        assert_eq!(sb.uuid, *b"0123456789abcdef");
    }

    #[tokio::test]
    async fn backup_superblocks_land_in_the_sparse_super_groups() {
        let dev = MemDevice::new(64 * MIB);
        let params = fixed_params(Profile::Ext4).no_journal();
        let report = format(&dev, &params).await.unwrap();
        let geom = Geometry::compute(64 * MIB, &params).unwrap();

        for group in [1u32, 3, 5, 7] {
            assert!(group < report.group_count);
            let at = geom.group_first_block(group) * geom.block_size as u64;
            let mut buf = [0u8; SUPERBLOCK_LEN];
            dev.read_at(at, &mut buf).await.unwrap();
            let sb = Superblock::decode(&buf)
                .unwrap_or_else(|e| panic!("group {group} backup: {e}"));
            assert_eq!(sb.block_group_nr, group as u16);
            assert_eq!(sb.blocks_count, 65536);
        }

        // Group 2 has no superblock, so no magic should be there.
        let at = geom.group_first_block(2) * geom.block_size as u64;
        let mut buf = [0u8; SUPERBLOCK_LEN];
        dev.read_at(at, &mut buf).await.unwrap();
        assert!(Superblock::decode(&buf).is_err());
    }

    #[tokio::test]
    async fn ext2_ext3_and_ext4_all_format() {
        for profile in [Profile::Ext2, Profile::Ext3, Profile::Ext4] {
            let dev = MemDevice::new(64 * MIB);
            let report = format(&dev, &fixed_params(profile))
                .await
                .unwrap_or_else(|e| panic!("{}: {e}", profile.name()));
            assert_eq!(report.blocks_count, 65536, "{}", profile.name());

            let mut buf = [0u8; SUPERBLOCK_LEN];
            dev.read_at(SUPERBLOCK_OFFSET, &mut buf).await.unwrap();
            let sb = Superblock::decode(&buf).unwrap();
            assert!(sb.verify_checksum(&buf), "{}", profile.name());

            let journalled = profile != Profile::Ext2;
            assert_eq!(report.journal_blocks > 0, journalled, "{}", profile.name());
            assert_eq!(sb.journal_inum != 0, journalled, "{}", profile.name());
        }
    }

    /// #45 (finding `98c0cd3f8e21`): lazy inode-table initialisation leaves a
    /// table unwritten only where a descriptor checksum vouches for
    /// `itable_unused`. On a medium full of old bytes, ext2, ext3 and ext4
    /// without `metadata_csum` / `uninit_bg` get every table zeroed (as
    /// `mke2fs -E lazy_itable_init=1` does) and check clean; ext4 with either
    /// checksum leaves the unused tables alone and still checks clean.
    #[tokio::test]
    async fn lazy_itable_init_zeroes_tables_no_checksum_vouches_for() {
        let cases: [(&str, Params, bool); 5] = [
            ("ext2", fixed_params(Profile::Ext2), true),
            ("ext3", fixed_params(Profile::Ext3), true),
            (
                "ext4 ^metadata_csum",
                fixed_params(Profile::Ext4).no_journal().features("^metadata_csum,^uninit_bg"),
                true,
            ),
            ("ext4", fixed_params(Profile::Ext4).no_journal(), false),
            (
                "ext4 uninit_bg",
                fixed_params(Profile::Ext4).no_journal().features("^metadata_csum,uninit_bg"),
                false,
            ),
        ];
        for (name, params, zeroed) in cases {
            let dev = MemDevice::new(64 * MIB);
            // Reused storage: every byte stale, nothing reads as zero.
            dev.write_at(0, &vec![0xa5u8; (64 * MIB) as usize]).await.unwrap();
            format(&dev, &params.lazy_itable_init(true))
                .await
                .unwrap_or_else(|e| panic!("{name}: {e}"));

            let fs = crate::fs::Filesystem::open(&dev).await.unwrap();
            let sb = fs.superblock().clone();
            let has_csum = sb.feature_ro_compat.intersects(
                RoCompatFeatures::METADATA_CSUM | RoCompatFeatures::GDT_CSUM,
            );
            assert_eq!(has_csum, !zeroed, "{name}: the case is what it says");
            let table_bytes = sb.itable_blocks_per_group() as usize * sb.block_size() as usize;
            for g in 1..sb.group_count() {
                let desc = fs.group_descs()[g as usize];
                let mut table = vec![0u8; table_bytes];
                dev.read_at(desc.inode_table * sb.block_size() as u64, &mut table)
                    .await
                    .unwrap();
                if zeroed {
                    assert!(table.iter().all(|&b| b == 0), "{name}: group {g}'s table kept stale bytes");
                    assert_eq!(desc.itable_unused, 0, "{name}: nothing vouches for a tail");
                } else {
                    assert_eq!(desc.itable_unused, sb.inodes_per_group, "{name}: group {g}");
                    assert!(table.iter().all(|&b| b == 0xa5), "{name}: group {g}'s table was written");
                }
            }
            drop(fs);
            let report = crate::fsck::check(&dev, &crate::fsck::FsckOptions::check_only().force(true))
                .await
                .unwrap();
            assert!(report.is_clean(), "{name}: {:?}", report.problems);
        }
    }

    /// Without flex_bg a group keeps BLOCK_UNINIT when it has no superblock
    /// or descriptor copy and nothing was allocated in it: its own bitmaps
    /// and table do not clear it (`ext2fs_initialize`, audit batch 1). Group
    /// 2 of a 64 MiB 1 KiB-block filesystem has no backup (sparse_super).
    #[tokio::test]
    async fn without_flex_bg_a_group_with_only_its_tables_is_block_uninit() {
        let dev = MemDevice::new(64 * MIB);
        let params = fixed_params(Profile::Ext4).no_journal().block_size(1024).features("^flex_bg");
        format(&dev, &params).await.unwrap();
        let fs = crate::fs::Filesystem::open(&dev).await.unwrap();
        let sb = fs.superblock().clone();
        assert!(sb.group_count() > 3);
        let d2 = fs.group_descs()[2];
        assert_ne!(d2.flags & bg_flags::BLOCK_UNINIT, 0, "group 2: {:#x}", d2.flags);
        assert_eq!(d2.block_bitmap_csum, 0, "an uninit group's bitmap is not written");
        // Group 1 carries a backup, group 0 the root: neither.
        assert_eq!(fs.group_descs()[1].flags & bg_flags::BLOCK_UNINIT, 0);
        assert_eq!(fs.group_descs()[0].flags & bg_flags::BLOCK_UNINIT, 0);
        drop(fs);
        let report = crate::fsck::check(&dev, &crate::fsck::FsckOptions::check_only().force(true))
            .await
            .unwrap();
        assert!(report.is_clean(), "{:?}", report.problems);
    }

    /// Many filesystems at once is the case the async surface exists for.
    #[tokio::test]
    async fn many_devices_format_concurrently() {
        let devices: Vec<Arc<MemDevice>> =
            (0..8).map(|_| Arc::new(MemDevice::new(16 * MIB))).collect();

        let mut tasks = Vec::new();
        for (i, dev) in devices.iter().enumerate() {
            let dev = Arc::clone(dev);
            tasks.push(tokio::spawn(async move {
                let params = fixed_params(Profile::Ext4)
                    .no_journal()
                    .label(format!("vol{i}"));
                format(&*dev, &params).await
            }));
        }

        for (i, task) in tasks.into_iter().enumerate() {
            let report = task.await.unwrap().unwrap();
            assert_eq!(report.label, format!("vol{i}"));
        }

        for dev in &devices {
            let mut buf = [0u8; SUPERBLOCK_LEN];
            dev.read_at(SUPERBLOCK_OFFSET, &mut buf).await.unwrap();
            assert!(Superblock::decode(&buf).is_ok());
        }
    }

    /// A device that reports 4 KiB sectors gets 4 KiB blocks without anyone
    /// asking — and a caller can still override it either way. This is the
    /// path a storage engine takes: its volumes are neither files nor block
    /// devices, so it states the sector size itself.
    #[tokio::test]
    async fn the_devices_sector_size_reaches_the_geometry() {
        // A device that says 4096 gets 4096-byte blocks, with no parameters.
        let dev = MemDevice::with_sector_size(64 * MIB, 4096);
        let report = format(&dev, &fixed_params(Profile::Ext4).no_journal())
            .await
            .unwrap();
        assert_eq!(report.block_size, 4096);

        // The same size on a 512-byte-sector device is a 1 KiB filesystem.
        let dev = MemDevice::with_sector_size(64 * MIB, 512);
        let report = format(&dev, &fixed_params(Profile::Ext4).no_journal())
            .await
            .unwrap();
        assert_eq!(report.block_size, 1024);

        // Params can raise it above what the device claimed — an image built
        // in a file for a 4 KiB-sector drive.
        let dev = MemDevice::with_sector_size(64 * MIB, 512);
        let params = fixed_params(Profile::Ext4).no_journal().sector_size(4096);
        let report = format(&dev, &params).await.unwrap();
        assert_eq!(report.block_size, 4096);
    }

    /// The device's sector is a floor the caller cannot dig under. A storage
    /// engine passing its API's `lba: 512` through for a volume that reports
    /// 4096 was getting a 1 KiB-block filesystem the volume could not write
    /// (#5); `mke2fs` refuses a block below the logical sector, and so do we.
    #[tokio::test]
    async fn params_cannot_lower_the_sector_below_the_device() {
        let dev = MemDevice::strict(256 * MIB, 4096);
        let params = fixed_params(Profile::Ext4).no_journal().sector_size(512);
        let report = format(&dev, &params).await.unwrap();
        assert_eq!(report.block_size, 4096, "512 asked for, 4096 is what the device can do");

        // An explicit block size below the device's sector is refused
        // outright rather than written and refused by the device halfway.
        let dev = MemDevice::strict(256 * MIB, 4096);
        let params = fixed_params(Profile::Ext4).no_journal().block_size(1024);
        assert!(format(&dev, &params).await.is_err());
    }

    #[tokio::test]
    async fn refuses_a_device_too_small_to_hold_a_filesystem() {
        let dev = MemDevice::new(16 * 1024);
        assert!(format(&dev, &fixed_params(Profile::Ext4)).await.is_err());
    }
}
