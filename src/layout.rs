//! Geometry.
//!
//! Where the filesystem's metadata goes, and how much of it there is. Mirrors
//! `ext2fs_initialize()` in `lib/ext2fs/initialize.c` and
//! `ext2fs_allocate_group_table()` in `lib/ext2fs/alloc_tables.c`.
//!
//! This module computes and never writes. [`Geometry::compute`] takes a device
//! size and [`Params`] and produces every number the formatter needs, so the
//! geometry can be tested — and diffed against a real `mke2fs` filesystem —
//! without touching a device.

#[cfg(not(feature = "std"))]
use alloc::vec::Vec;

use crate::error::{Error, Result};
use crate::features::{CompatFeatures, FeatureMasks, IncompatFeatures, RoCompatFeatures};
use crate::params::{JournalSize, Params, SizeType};
use crate::structs::superblock::{self, MIN_DESC_SIZE, MIN_DESC_SIZE_64BIT};

/// Metadata blocks a single block group holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupLayout {
    /// Group number.
    pub group: u32,
    /// First block of the group.
    pub first_block: u64,
    /// Last block of the group, inclusive.
    pub last_block: u64,
    /// Whether a superblock copy and group descriptor table live here.
    pub has_super: bool,
    /// Block holding the block bitmap.
    pub block_bitmap: u64,
    /// Block holding the inode bitmap.
    pub inode_bitmap: u64,
    /// First block of the inode table.
    pub inode_table: u64,
}

impl GroupLayout {
    /// Blocks in this group — the last one may be short.
    pub fn block_count(&self) -> u32 {
        (self.last_block - self.first_block + 1) as u32
    }
}

/// The complete geometry of a filesystem.
#[derive(Debug, Clone, PartialEq)]
pub struct Geometry {
    /// Block size in bytes.
    pub block_size: u32,
    /// `s_log_block_size`.
    pub log_block_size: u32,
    /// Total blocks.
    pub blocks_count: u64,
    /// `s_first_data_block` — 1 when blocks are 1 KiB, else 0.
    pub first_data_block: u32,
    /// Blocks per group.
    pub blocks_per_group: u32,
    /// `s_log_cluster_size`: the log of the cluster size over 1024. Equal to
    /// `log_block_size` unless `bigalloc` is set.
    pub log_cluster_size: u32,
    /// `s_clusters_per_group`: bits in a block bitmap. Equal to
    /// `blocks_per_group` unless `bigalloc` is set.
    pub clusters_per_group: u32,
    /// Blocks reserved for root.
    pub r_blocks_count: u64,
    /// Total inodes.
    pub inodes_count: u32,
    /// Inodes per group.
    pub inodes_per_group: u32,
    /// Inode size in bytes.
    pub inode_size: u16,
    /// Blocks one group's inode table occupies.
    pub itable_blocks_per_group: u32,
    /// Number of block groups.
    pub group_count: u32,
    /// Group descriptor size, 32 or 64.
    pub desc_size: u16,
    /// Blocks the group descriptor table occupies.
    pub desc_blocks: u32,
    /// Reserved group descriptor blocks, for growing the filesystem later.
    pub reserved_gdt_blocks: u16,
    /// `s_log_groups_per_flex`, zero when `flex_bg` is off.
    pub log_groups_per_flex: u8,
    /// Whether descriptors are distributed per meta block group.
    pub meta_bg: bool,
    /// `s_first_meta_bg` — the first meta block group using the new layout.
    pub first_meta_bg: u32,
    /// The resolved feature masks.
    pub features: FeatureMasks,
}

impl Geometry {
    /// Compute the geometry for a device of `size_bytes`.
    pub fn compute(size_bytes: u64, params: &Params) -> Result<Self> {
        let mut features = params
            .resolve_features()
            .map_err(Error::IncompatibleFeatures)?;

        // mke2fs -m: "invalid reserved blocks percent" outside 0..=50. More
        // than half reserved is a superblock e2fsck calls corrupt.
        if !(0.0..=50.0).contains(&params.reserved_percent) {
            return Err(Error::InvalidParams(format!(
                "invalid reserved blocks percent - {}",
                params.reserved_percent
            )));
        }

        let class = SizeType::of(size_bytes);
        let (profile_block_size, profile_inode_ratio, profile_inode_size) =
            crate::params::profile_defaults(class, params.usage_types.as_deref());

        // The device's sector is the floor. `mke2fs` raises its default block
        // size to the logical sector size, which is why the same 256 MiB image
        // gets 1 KiB blocks on a 512-byte-sector device and 4 KiB blocks on a
        // 4 KiB-sector one. Getting this wrong produces a filesystem that is
        // valid on paper and unwritable on the device it was made for.
        let sector_size = params.sector_size.unwrap_or(512).max(1);
        let block_size = match params.block_size {
            Some(explicit) => {
                if explicit < sector_size {
                    return Err(Error::invalid(format!(
                        "a block size of {explicit} is smaller than the device's \
                         {sector_size}-byte sector; the filesystem could not be written \
                         a block at a time"
                    )));
                }
                explicit
            }
            None => profile_block_size.max(sector_size),
        };
        validate_block_size(block_size)?;
        let log_block_size = block_size.trailing_zeros() - 10;

        // `bigalloc` (#12): the block bitmap counts clusters of 2^n blocks.
        // `mke2fs -C` / `mke2fs.conf`'s `cluster_size`, 16 blocks when absent.
        let bigalloc = features.ro_compat.contains(RoCompatFeatures::BIGALLOC);
        let log_cluster_size = match (bigalloc, params.cluster_size) {
            (false, None) => log_block_size,
            (false, Some(_)) => {
                return Err(Error::invalid(
                    "specifying a cluster size requires the bigalloc feature",
                ))
            }
            (true, cluster) => {
                let cluster = cluster.unwrap_or(block_size * 16);
                validate_cluster_size(cluster, block_size)?;
                cluster.trailing_zeros() - 10
            }
        };
        let cluster_bits = log_cluster_size - log_block_size;
        if bigalloc && block_size == 1024 {
            // `s_first_data_block` is 0 there while the superblock stays at
            // block 1, a case `ext2fs_super_and_bgd_loc2` special-cases and
            // nothing in this crate's readers does. Refused, not mis-made.
            return Err(Error::invalid(
                "bigalloc with 1024-byte blocks is not supported; use a block size of \
                 2048 or more",
            ));
        }

        let inode_size = params.inode_size.unwrap_or(profile_inode_size);
        validate_inode_size(inode_size, block_size)?;

        // A 1 KiB filesystem cannot put block 0 to use: the superblock lives at
        // byte 1024, which *is* block 1, so data starts there.
        let first_data_block = if block_size == 1024 { 1 } else { 0 };

        let mut blocks_count = size_bytes / block_size as u64;
        if blocks_count <= first_data_block as u64 {
            return Err(Error::DeviceTooSmall {
                available: blocks_count,
                needed: first_data_block as u64 + 1,
                block_size,
            });
        }

        // Requested inode count, before it is rounded to fill inode tables.
        //
        // The ratio's answer is a 64-bit number, and from 256 TiB at the huge
        // class's 64 KiB ratio it no longer fits the 32-bit `s_inodes_count`
        // (exactly 2^32 there, which a cast makes 0 — #9). `mke2fs` caps it at
        // 2^32 − 1 when the filesystem is 64bit and otherwise refuses ("too
        // many inodes, raise inode ratio?"). Either way, never fewer than the
        // reserved inodes plus one (`ext2fs_initialize`).
        let requested_inodes = match params.inodes_count {
            Some(n) => n.max(superblock::GOOD_OLD_FIRST_INO + 1),
            None => {
                // `mke2fs`: a profile's ratio is raised to the cluster size
                // under bigalloc (an explicit `-i` is not).
                let ratio = match params.inode_ratio {
                    Some(r) => validate_inode_ratio(r)?,
                    None => profile_inode_ratio.max(1024 << log_cluster_size),
                } as u64;
                let n = ((blocks_count * block_size as u64) / ratio).max(16);
                match u32::try_from(n) {
                    Ok(n) => n,
                    Err(_) if features.incompat.contains(IncompatFeatures::SIXTY_FOUR_BIT) => {
                        u32::MAX
                    }
                    Err(_) => {
                        return Err(Error::invalid(format!(
                            "too many inodes ({n}), raise the inode ratio"
                        )))
                    }
                }
            }
        };

        // `mke2fs -g`: a multiple of 8 (the bitmap is spliced a byte at a
        // time), and between 256 and the bits in the one-block block bitmap
        // (finding `b149e6d4977b`: `-b 1024 -g 16384` used to be accepted and
        // overran the bitmap). 0 is no request at all, as `mke2fs -g 0` and
        // `ext2fs_initialize`'s `set_field` both read it. Then the cap at
        // `EXT2_MAX_BLOCKS_PER_GROUP`, which only 64 KiB blocks reach.
        //
        // Under bigalloc `-g` counts clusters (`mke2fs` moves it to
        // `s_clusters_per_group`), the default is a bitmap block's bits but
        // one byte short from 128 MiB clusters on, and the blocks per group
        // it implies must stay below 2^32 (`ext2fs_initialize`).
        let mut blocks_per_group = if bigalloc {
            let cpg = match params.blocks_per_group {
                Some(n) if n != 0 => validate_blocks_per_group(n, block_size)?,
                _ if log_cluster_size + 15 < 32 => block_size * 8,
                _ => (block_size - 1) * 8,
            }
            .min(max_blocks_per_group());
            u32::try_from((cpg as u64) << cluster_bits).map_err(|_| {
                Error::invalid(format!(
                    "{cpg} clusters of {} bytes make a block group past 2^32 blocks",
                    1024u64 << log_cluster_size
                ))
            })?
        } else {
            match params.blocks_per_group {
                None | Some(0) => block_size * 8,
                Some(n) => validate_blocks_per_group(n, block_size)?,
            }
            .min(max_blocks_per_group())
        };

        // The block count is a whole number of clusters (`ext2fs_initialize`
        // masks it); the inode count above was asked of the device's, as
        // `mke2fs` asks it.
        let device_blocks = blocks_count;
        // mke2fs: past 2^32 − 1 blocks a 64bit filesystem has no resize inode
        // (its double-indirect map cannot address the reserved blocks), the
        // feature cleared before `ext2fs_initialize` sizes anything. Kept, it
        // was a resize inode with no blocks, which e2fsck calls invalid.
        if device_blocks > u32::MAX as u64
            && features.incompat.contains(IncompatFeatures::SIXTY_FOUR_BIT)
        {
            features.compat.remove(CompatFeatures::RESIZE_INODE);
        }
        let cluster_mask = (1u64 << cluster_bits) - 1;
        blocks_count &= !cluster_mask;

        // `mke2fs` reserves the percentage of the device's blocks
        // (`fs_param`), and `ext2fs_initialize` copies that count once,
        // before its `retry:` label. Only trimming a short last group
        // rescales it, by the ratio of the two counts, and the inode retry
        // that resets the block count does not reset it: 129 MiB at 4 KiB
        // blocks reserves 1596 blocks of 33024, not 5 % of them. A cast to an
        // integer truncates toward zero, as the assignment to a `blk64_t`
        // does (`f64::floor` is `std`).
        let device_reserved =
            ((device_blocks as f64) * params.reserved_percent / 100.0) as u64;
        let reserved_ratio = 100.0 * device_reserved as f64 / device_blocks as f64;
        let mut r_blocks_count = device_reserved;

        let desc_size = if features.incompat.contains(IncompatFeatures::SIXTY_FOUR_BIT) {
            MIN_DESC_SIZE_64BIT
        } else {
            MIN_DESC_SIZE
        };
        let desc_per_block = block_size / desc_size as u32;

        // The loop mirrors initialize.c's `retry:` label. Two things can send
        // it round again: too many inodes to fit one group's bitmap, and a
        // final group too short to hold its own metadata.
        let (group_count, desc_blocks, inodes_per_group, itable_blocks_per_group, reserved_gdt) = loop {
            let group_count =
                (blocks_count - first_data_block as u64).div_ceil(blocks_per_group as u64) as u32;
            if group_count == 0 {
                return Err(Error::DeviceTooSmall {
                    available: blocks_count,
                    needed: 1,
                    block_size,
                });
            }
            let desc_blocks = group_count.div_ceil(desc_per_block);

            let mut ipg = requested_inodes.div_ceil(group_count);
            if ipg > block_size * 8 {
                // One group's inode bitmap is a single block; more inodes than
                // it has bits cannot be addressed. mke2fs shrinks the group
                // and tries again rather than failing.
                //
                // The block count goes back to the device's, as
                // `ext2fs_initialize` resets it from `param` here: a count
                // trimmed for the old group size's short last group would
                // trim every smaller group the same way, and the retry would
                // never fit (#29, 129 MiB at 4 KiB sectors).
                // Under bigalloc `mke2fs` does not retry: too many inodes.
                if !bigalloc && blocks_per_group >= 256 {
                    blocks_per_group -= 8;
                    blocks_count = device_blocks;
                    continue;
                }
                return Err(Error::invalid(
                    "too many inodes requested for this block size",
                ));
            }
            ipg = ipg.min(max_inodes_per_group(block_size, inode_size));

            // Round the inode count out to fill whole inode-table blocks, then
            // down to a multiple of 8 so the bitmap splices on byte boundaries.
            // Rounding out can carry the total past 32 bits; `initialize.c`'s
            // `ipg_retry` then takes one inode off the request and rounds
            // again until it fits.
            let inodes_per_block = block_size / inode_size as u32;
            let (ipg, itable_blocks) = loop {
                let itable_blocks = ipg.div_ceil(inodes_per_block);
                let rounded = (itable_blocks * inodes_per_block).max(8) & !7;
                if rounded as u64 * group_count as u64 <= u32::MAX as u64 {
                    break (rounded, (rounded * inode_size as u32).div_ceil(block_size));
                }
                if ipg <= 1 {
                    return Err(Error::invalid(format!(
                        "{group_count} block groups cannot each hold an inode table \
                         within the 32-bit inode count"
                    )));
                }
                ipg -= 1;
            };

            let reserved_gdt = if features.compat.contains(CompatFeatures::RESIZE_INODE) {
                calc_reserved_gdt_blocks(
                    blocks_count,
                    first_data_block,
                    blocks_per_group,
                    desc_per_block,
                    desc_blocks,
                    block_size,
                )
            } else {
                0
            };

            // Does the final, possibly short, group have room for its own
            // metadata? If not, drop it and recompute.
            let overhead_last = 2
                + itable_blocks
                + if has_super_in(group_count - 1, group_count, &features) {
                    1 + desc_blocks + reserved_gdt as u32
                } else {
                    0
                };
            let rem =
                ((blocks_count - first_data_block as u64) % blocks_per_group as u64) as u32;
            if group_count == 1 && rem != 0 && rem < overhead_last {
                return Err(Error::DeviceTooSmall {
                    available: blocks_count,
                    needed: overhead_last as u64,
                    block_size,
                });
            }
            if rem != 0 && rem < overhead_last + 50 {
                blocks_count -= rem as u64;
                r_blocks_count = (reserved_ratio * blocks_count as f64 / 100.0) as u64;
                continue;
            }

            break (
                group_count,
                desc_blocks,
                ipg,
                itable_blocks,
                reserved_gdt,
            );
        };

        let inodes_count = inodes_per_group
            .checked_mul(group_count)
            .ok_or_else(|| Error::invalid("inode count overflows 32 bits"))?;

        // The reserved inodes (1 to 10), lost+found (11) and the orphan file
        // (12) are all written into group 0. A group too small to hold them
        // would put some in group 1's numbering and group 0's table, which
        // no checker accepts (#9 reached it at 8 inodes per group).
        let group0_inodes = superblock::GOOD_OLD_FIRST_INO
            + features.compat.contains(CompatFeatures::ORPHAN_FILE) as u32;
        if inodes_per_group < group0_inodes {
            return Err(Error::invalid(format!(
                "{inodes_per_group} inodes per group cannot hold the {group0_inodes} \
                 inodes group 0 needs; request more inodes"
            )));
        }

        // A descriptor table that would swallow three quarters of a block group
        // is the point at which a contiguous table stops being workable, and
        // `mke2fs` switches to meta_bg: one descriptor block per meta block
        // group, kept in that meta group rather than copied whole into every
        // superblock backup. The resize inode goes with it, since there is no
        // longer a contiguous table for reserved blocks to extend.
        let mut reserved_gdt = reserved_gdt;
        let mut meta_bg = features.incompat.contains(IncompatFeatures::META_BG);
        if reserved_gdt as u32 + desc_blocks > blocks_per_group * 3 / 4 {
            meta_bg = true;
        }
        if meta_bg {
            features.incompat |= IncompatFeatures::META_BG;
            features.compat.remove(CompatFeatures::RESIZE_INODE);
            reserved_gdt = 0;
        }
        let first_meta_bg = if meta_bg {
            params.first_meta_bg.unwrap_or(0)
        } else {
            0
        };

        // Even distributed, a single descriptor block plus a superblock copy
        // has to fit in a group.
        if meta_bg && 2 + itable_blocks_per_group + 2 > blocks_per_group {
            return Err(Error::invalid(
                "block groups are too small to hold their own metadata",
            ));
        }

        let log_groups_per_flex = if features.incompat.contains(IncompatFeatures::FLEX_BG) {
            let size = params.flex_bg_size.unwrap_or(16);
            if !size.is_power_of_two() {
                return Err(Error::invalid(format!(
                    "flex_bg size {size} is not a power of two"
                )));
            }
            size.trailing_zeros() as u8
        } else {
            0
        };

        // A filesystem must not advertise a journal it does not have.
        //
        // The feature comes from the profile and the *size* from a size class,
        // and below `default_journal_blocks`'s floor that class declines to
        // make one. Resolving the features before the block count is known
        // meant the bit survived the journal: the result was a superblock with
        // `has_journal` set, no journal blocks and no journal inode — a shape
        // `mke2fs` never emits and a kernel will not mount. It lands on the
        // smallest filesystems, which is where it is least likely to be
        // noticed. See issue #3.
        //
        // `normalise` runs again rather than the dependent features being
        // cleared by hand here, so there is one place that knows an orphan
        // file needs a journal to replay it.
        if matches!(params.journal, JournalSize::Default)
            && features.compat.contains(CompatFeatures::HAS_JOURNAL)
            && crate::journal::default_journal_blocks(blocks_count).is_none()
        {
            features.compat.remove(CompatFeatures::HAS_JOURNAL);
            crate::params::normalise(&mut features).map_err(Error::IncompatibleFeatures)?;
        }

        if r_blocks_count >= blocks_count {
            return Err(Error::invalid(
                "reserved blocks would be the whole filesystem",
            ));
        }

        // Block numbers past 2^32 need 64-bit descriptors to address them at
        // all. 16 TiB of 4 KiB blocks is exactly the boundary.
        if blocks_count > u32::MAX as u64
            && !features.incompat.contains(IncompatFeatures::SIXTY_FOUR_BIT)
        {
            return Err(Error::IncompatibleFeatures(format!(
                "{blocks_count} blocks needs the 64bit feature; without it a filesystem \
                 tops out at {} blocks ({} TiB at {block_size}-byte blocks)",
                u32::MAX,
                (u32::MAX as u64 * block_size as u64) / (1024 * 1024 * 1024 * 1024),
            )));
        }

        let geom = Self {
            block_size,
            log_block_size,
            blocks_count,
            first_data_block,
            blocks_per_group,
            log_cluster_size,
            clusters_per_group: blocks_per_group >> cluster_bits,
            r_blocks_count,
            inodes_count,
            inodes_per_group,
            inode_size,
            itable_blocks_per_group,
            group_count,
            desc_size,
            desc_blocks,
            reserved_gdt_blocks: reserved_gdt,
            log_groups_per_flex,
            meta_bg,
            first_meta_bg,
            features,
        };

        // Validate placement at the boundaries rather than materialising every
        // group: a 64 TiB filesystem has over half a million of them, and the
        // only one that can run past the end of the device is the last.
        geom.group(geom.group_count - 1)?;
        Ok(geom)
    }

    /// Whether group `g` carries a superblock backup and descriptor table.
    pub fn has_super(&self, group: u32) -> bool {
        has_super_in(group, self.group_count, &self.features)
    }

    /// `s_backup_bgs`: the two groups that carry a backup under
    /// `sparse_super2`, `[0, 0]` without it (see [`sparse_super2_backups`]).
    pub fn backup_bgs(&self) -> [u32; 2] {
        if self.features.compat.contains(CompatFeatures::SPARSE_SUPER2) {
            sparse_super2_backups(self.group_count)
        } else {
            [0, 0]
        }
    }

    /// First block of a group.
    pub fn group_first_block(&self, group: u32) -> u64 {
        self.first_data_block as u64 + group as u64 * self.blocks_per_group as u64
    }

    /// Last block of a group, inclusive, clamped to the end of the filesystem.
    pub fn group_last_block(&self, group: u32) -> u64 {
        (self.group_first_block(group) + self.blocks_per_group as u64 - 1)
            .min(self.blocks_count - 1)
    }

    /// Group descriptors that fit in one block.
    pub fn desc_per_block(&self) -> u32 {
        self.block_size / self.desc_size as u32
    }

    /// Groups covered by one descriptor block — a meta block group.
    pub fn meta_bg_size(&self) -> u32 {
        self.desc_per_block()
    }

    /// Which meta block group a group belongs to.
    pub fn meta_bg_of(&self, group: u32) -> u32 {
        group / self.meta_bg_size()
    }

    /// Whether `group` keeps a copy of a descriptor block.
    ///
    /// Under meta_bg, a meta block group's single descriptor block is kept in
    /// its first, second and last group — three copies near the descriptors
    /// they describe, rather than the whole table repeated in every superblock
    /// backup. `ext2fs_super_and_bgd_loc2()`.
    pub fn group_has_desc(&self, group: u32) -> bool {
        if !self.meta_bg || self.meta_bg_of(group) < self.first_meta_bg {
            return self.has_super(group);
        }
        let size = self.meta_bg_size();
        let within = group % size;
        within == 0 || within == 1 || within == size - 1
    }

    /// Descriptor blocks group `group` stores: the whole table under the
    /// classic layout, a single block under meta_bg.
    pub fn desc_blocks_in_group(&self, group: u32) -> u32 {
        if !self.group_has_desc(group) {
            return 0;
        }
        if !self.meta_bg {
            self.desc_blocks + self.reserved_gdt_blocks as u32
        } else if self.meta_bg_of(group) < self.first_meta_bg {
            self.old_desc_blocks()
        } else {
            1
        }
    }

    /// Blocks of the classic table each of its copies holds
    /// (`old_desc_blocks` in `ext2fs_super_and_bgd_loc2` / `ext2fs_flush2`):
    /// the whole table and its reserved blocks without meta_bg, and under it
    /// only the blocks before `first_meta_bg` (#37). Every later block lives
    /// in its own meta block group.
    pub fn old_desc_blocks(&self) -> u32 {
        if self.meta_bg {
            self.first_meta_bg.min(self.desc_blocks)
        } else {
            self.desc_blocks + self.reserved_gdt_blocks as u32
        }
    }

    /// Where group `group`'s descriptor block copy starts, if it has one.
    pub fn desc_block_location(&self, group: u32) -> Option<u64> {
        if !self.group_has_desc(group) {
            return None;
        }
        Some(self.group_first_block(group) + self.has_super(group) as u64)
    }

    /// Blocks group `group` spends on a superblock copy and descriptors.
    ///
    /// Always a contiguous prefix of the group, under either layout.
    pub fn super_overhead(&self, group: u32) -> u32 {
        self.has_super(group) as u32 + self.desc_blocks_in_group(group)
    }

    /// Groups per flex group.
    pub fn flex_bg_size(&self) -> u32 {
        1 << self.log_groups_per_flex
    }

    /// Blocks per cluster, as a power of two (`cluster_ratio_bits`).
    pub fn cluster_bits(&self) -> u32 {
        self.log_cluster_size - self.log_block_size
    }

    /// Blocks per cluster (`EXT2FS_CLUSTER_RATIO`): 1 without bigalloc.
    pub fn cluster_ratio(&self) -> u64 {
        1 << self.cluster_bits()
    }

    /// Clusters spent on metadata across the filesystem: the superblock and
    /// descriptor copies, bitmaps and inode tables, counted as
    /// `ext2fs_count_used_clusters` counts them once the table has been
    /// allocated. Without bigalloc that is [`overhead_blocks`]; with it a
    /// cluster holding any metadata counts once (`s_overhead_clusters`).
    ///
    /// [`overhead_blocks`]: Self::overhead_blocks
    pub fn overhead_clusters(&self) -> Result<u64> {
        let bits = self.cluster_bits();
        if bits == 0 {
            return Ok(self.overhead_blocks());
        }
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        for group in 0..self.group_count {
            let len = self.super_overhead(group) as u64;
            if len > 0 {
                ranges.push((self.group_first_block(group), len));
            }
            if self.flex_first_group(group) == group {
                ranges.extend(self.flex_metadata_runs(group)?);
            }
        }
        let mut clusters: Vec<(u64, u64)> = ranges
            .into_iter()
            .map(|(start, len)| (start >> bits, (start + len - 1) >> bits))
            .collect();
        clusters.sort_unstable();
        let mut total = 0u64;
        let mut open: Option<(u64, u64)> = None;
        for (lo, hi) in clusters {
            match open {
                Some((a, b)) if lo <= b + 1 => open = Some((a, b.max(hi))),
                Some((a, b)) => {
                    total += b - a + 1;
                    open = Some((lo, hi));
                }
                None => open = Some((lo, hi)),
            }
        }
        if let Some((a, b)) = open {
            total += b - a + 1;
        }
        Ok(total)
    }

    /// Total blocks spent on metadata across the filesystem.
    pub fn overhead_blocks(&self) -> u64 {
        (0..self.group_count)
            .map(|g| {
                self.super_overhead(g) as u64 + 2 + self.itable_blocks_per_group as u64
            })
            .sum()
    }

    /// Whether a block belongs to some group's superblock copy, group
    /// descriptor table or reserved descriptor blocks.
    pub fn in_super_region(&self, block: u64) -> bool {
        if block < self.first_data_block as u64 || block >= self.blocks_count {
            return true;
        }
        let group =
            ((block - self.first_data_block as u64) / self.blocks_per_group as u64) as u32;
        if group >= self.group_count {
            return true;
        }
        // Not guarded on `has_super`: under meta_bg a group can hold a
        // descriptor block copy and no superblock backup at all, and the
        // descriptor still occupies the front of the group. `super_overhead`
        // is already zero when the group holds neither.
        block < self.group_first_block(group) + self.super_overhead(group) as u64
    }

    /// The first group of the flex group `group` belongs to.
    pub fn flex_first_group(&self, group: u32) -> u32 {
        if self.log_groups_per_flex == 0 {
            return group;
        }
        let flex = self.flex_bg_size();
        (group / flex) * flex
    }

    /// How many groups that flex group actually has — the last may be short.
    pub fn flex_members(&self, flex_first: u32) -> u32 {
        if self.log_groups_per_flex == 0 {
            return 1;
        }
        self.flex_bg_size().min(self.group_count - flex_first)
    }

    /// Place the bitmaps and inode tables for one flex group.
    ///
    /// Not arithmetic: metadata is *allocated*, taking the next free blocks and
    /// stepping over any superblock copy, descriptor table or reserved
    /// descriptor blocks in the way. A flex group's inode tables can run past
    /// the end of its leading group, and when they meet the next group's
    /// superblock backup they resume after it.
    ///
    /// The golden 256 MiB reference shows exactly this: fifteen inode tables
    /// run contiguously from block 292, and the sixteenth — which would have
    /// landed on group 1's backup superblock at 8193 — starts at 8452 instead.
    /// Treating the region as one contiguous run instead produces group
    /// descriptors e2fsck rejects with "bad block for inode table".
    fn place_flex(&self, flex_first: u32) -> Result<Vec<(u64, u64, u64)>> {
        let members = self.flex_members(flex_first) as usize;
        let itable_len = self.itable_blocks_per_group as u64;
        let mut cursor = self.group_first_block(flex_first);

        // The next single free block.
        let take_one = |cursor: &mut u64| -> Result<u64> {
            while *cursor < self.blocks_count && self.in_super_region(*cursor) {
                *cursor += 1;
            }
            if *cursor >= self.blocks_count {
                return Err(Error::DeviceTooSmall {
                    available: self.blocks_count,
                    needed: *cursor + 1,
                    block_size: self.block_size,
                });
            }
            let block = *cursor;
            *cursor += 1;
            Ok(block)
        };

        // `ext2fs_allocate_group_table`'s `table_offset`: the inode bitmaps
        // are searched for from the first block bitmap plus that many
        // blocks, and the inode tables from the first inode bitmap plus it.
        // A full flex group's is its size, a short last one's its member
        // count — except that a last flex group of exactly one member gets
        // `(last_grp & (size - 1)) + 1`'s 0 replaced by the full size, which
        // leaves a gap: 1 KiB-block 4 MiB, one group, puts the block bitmap
        // at 34, the inode bitmap at 50 and the table at 66 (#62).
        let slots = if members == 1 && flex_first + 1 == self.group_count {
            self.flex_bg_size() as u64
        } else {
            members as u64
        };

        let mut block_bitmaps = Vec::with_capacity(members);
        for _ in 0..members {
            block_bitmaps.push(take_one(&mut cursor)?);
        }
        cursor = cursor.max(block_bitmaps[0] + slots);
        let mut inode_bitmaps = Vec::with_capacity(members);
        for _ in 0..members {
            inode_bitmaps.push(take_one(&mut cursor)?);
        }
        cursor = cursor.max(inode_bitmaps[0] + slots);

        // An inode table is one contiguous run, so a partial gap is no use.
        let mut inode_tables = Vec::with_capacity(members);
        for _ in 0..members {
            let start = loop {
                while cursor < self.blocks_count && self.in_super_region(cursor) {
                    cursor += 1;
                }
                if cursor + itable_len > self.blocks_count {
                    return Err(Error::DeviceTooSmall {
                        available: self.blocks_count,
                        needed: cursor + itable_len,
                        block_size: self.block_size,
                    });
                }
                // Does the whole run clear the obstructions?
                match (cursor..cursor + itable_len).find(|&b| self.in_super_region(b)) {
                    None => break cursor,
                    Some(blocked) => cursor = blocked + 1,
                }
            };
            inode_tables.push(start);
            cursor = start + itable_len;
        }

        Ok((0..members)
            .map(|i| (block_bitmaps[i], inode_bitmaps[i], inode_tables[i]))
            .collect())
    }

    /// Where group `g` keeps its bitmaps and inode table.
    ///
    /// Without `flex_bg` a group's metadata sits at the front of that group.
    /// With it, the metadata for every group in a flex group is packed together
    /// at the front of the flex group: all the block bitmaps, then all the
    /// inode bitmaps, then all the inode tables.
    ///
    /// Computed rather than stored — a 64 TiB filesystem has over half a
    /// million groups. The cost is bounded by the flex group size, not by the
    /// filesystem, so any single group is cheap to place.
    pub fn group(&self, g: u32) -> Result<GroupLayout> {
        if g >= self.group_count {
            return Err(Error::invalid(format!(
                "group {g} is past the last group ({})",
                self.group_count - 1
            )));
        }

        let flex_first = self.flex_first_group(g);
        let placement = self.place_flex(flex_first)?;
        let (block_bitmap, inode_bitmap, inode_table) = placement[(g - flex_first) as usize];

        Ok(GroupLayout {
            group: g,
            first_block: self.group_first_block(g),
            last_block: self.group_last_block(g),
            has_super: self.has_super(g),
            block_bitmap,
            inode_bitmap,
            inode_table,
        })
    }

    /// Every metadata block belonging to the flex group containing `group`.
    ///
    /// Returned as `(start, len)` runs, which is what a bitmap builder wants:
    /// marking ranges rather than testing every block keeps a large filesystem
    /// from costing one predicate call per block.
    pub fn flex_metadata_runs(&self, group: u32) -> Result<Vec<(u64, u64)>> {
        let flex_first = self.flex_first_group(group);
        let placement = self.place_flex(flex_first)?;
        let itable_len = self.itable_blocks_per_group as u64;

        let mut runs = Vec::with_capacity(placement.len() * 3);
        for (bb, ib, it) in placement {
            runs.push((bb, 1));
            runs.push((ib, 1));
            runs.push((it, itable_len));
        }
        Ok(runs)
    }

    /// Every group's layout, computed as the iterator advances.
    pub fn groups(&self) -> impl Iterator<Item = Result<GroupLayout>> + '_ {
        (0..self.group_count).map(move |g| self.group(g))
    }
}

/// Whether group `group` of a filesystem of `group_count` groups carries a
/// superblock, as `ext2fs_bg_has_super()` answers it: under `sparse_super2`
/// group 0 and the two groups of [`sparse_super2_backups`] (#23), otherwise
/// [`has_super_for`].
pub fn has_super_in(group: u32, group_count: u32, features: &FeatureMasks) -> bool {
    if features.compat.contains(CompatFeatures::SPARSE_SUPER2) {
        return group == 0 || sparse_super2_backups(group_count).contains(&group);
    }
    has_super_for(group, features)
}

/// `s_backup_bgs` as `mke2fs` sets it under `sparse_super2` (`ext2fs_initialize`):
/// requested `[1, ~0]`, each clamped to the last group, a duplicate dropped to
/// 0 and the pair sorted. Group 1 and the last group; `[0, 1]` with two
/// groups, `[0, 0]` (no backup) with one.
pub fn sparse_super2_backups(group_count: u32) -> [u32; 2] {
    let last = group_count.saturating_sub(1);
    // ~0 clamped to the last group is the last group.
    let mut bgs = [1u32.min(last), last];
    if bgs[1] == bgs[0] {
        bgs[1] = 0;
    }
    if bgs[0] > bgs[1] {
        bgs.swap(0, 1);
    }
    bgs
}

/// Whether a group carries a superblock backup by the `sparse_super` rule.
///
/// With `sparse_super` that is groups 0 and 1 and every power of 3, 5 and 7.
/// Without it, every group does. `ext2fs_bg_has_super()` without
/// `sparse_super2`, which needs the group count: [`has_super_in`].
pub fn has_super_for(group: u32, features: &FeatureMasks) -> bool {
    if !features
        .ro_compat
        .contains(RoCompatFeatures::SPARSE_SUPER)
    {
        return true;
    }
    if group <= 1 {
        return true;
    }
    if group % 2 == 0 {
        return false;
    }
    [3u32, 5, 7].iter().any(|&base| is_power_of(group, base))
}

fn is_power_of(mut n: u32, base: u32) -> bool {
    if n == 0 {
        return false;
    }
    while n % base == 0 {
        n /= base;
    }
    n == 1
}

/// `calc_reserved_gdt_blocks()` from `initialize.c`.
///
/// Enough reserved descriptor blocks to grow the filesystem 1024-fold, capped
/// at what one indirect block can address — the resize inode reaches them
/// through a single indirect block, so that is a hard ceiling.
fn calc_reserved_gdt_blocks(
    blocks_count: u64,
    first_data_block: u32,
    blocks_per_group: u32,
    desc_per_block: u32,
    desc_blocks: u32,
    block_size: u32,
) -> u16 {
    let max_blocks = if blocks_count < u32::MAX as u64 / 1024 {
        blocks_count * 1024
    } else {
        u32::MAX as u64
    };
    let rsv_groups = (max_blocks - first_data_block as u64).div_ceil(blocks_per_group as u64);
    let rsv_gdb = (rsv_groups.div_ceil(desc_per_block as u64) as u32).saturating_sub(desc_blocks);
    let addr_per_block = block_size / 4;
    rsv_gdb.min(addr_per_block) as u16
}

/// `EXT2_MAX_BLOCKS_PER_GROUP` — the 16-bit free-block counter sets the ceiling.
fn max_blocks_per_group() -> u32 {
    (1 << 16) - 8
}

/// `EXT2_MAX_INODES_PER_GROUP`
fn max_inodes_per_group(block_size: u32, inode_size: u16) -> u32 {
    (1 << 16) - (block_size / inode_size as u32)
}

fn validate_block_size(block_size: u32) -> Result<()> {
    if !(1024..=65536).contains(&block_size) || !block_size.is_power_of_two() {
        return Err(Error::invalid(format!(
            "block size {block_size} must be a power of two between 1024 and 65536"
        )));
    }
    Ok(())
}

/// `mke2fs -g`'s two checks: `blocks per group must be multiple of 8`
/// at option parsing, and `blocks per group count out of range` once the
/// block size is known (256 to `8 × blocksize`, one bitmap block's bits).
fn validate_blocks_per_group(n: u32, block_size: u32) -> Result<u32> {
    if n % 8 != 0 {
        return Err(Error::invalid(format!(
            "blocks per group must be multiple of 8 (got {n})"
        )));
    }
    let max = block_size * 8;
    if !(256..=max).contains(&n) {
        return Err(Error::invalid(format!(
            "blocks per group count {n} out of range (256 to {max} with \
             {block_size}-byte blocks)"
        )));
    }
    Ok(n)
}

/// `mke2fs -C` (`invalid cluster size`: above 1 KiB, at most 512 MiB) and
/// `The cluster size may not be smaller than the block size`. `mke2fs`
/// takes the log of whatever it is given, rounding a size that is not a
/// power of two down; this refuses it instead.
fn validate_cluster_size(cluster: u32, block_size: u32) -> Result<()> {
    const MAX: u32 = 512 << 20;
    if !cluster.is_power_of_two() || cluster > MAX {
        return Err(Error::invalid(format!(
            "invalid cluster size {cluster}: a power of two up to {MAX}"
        )));
    }
    if cluster < block_size {
        return Err(Error::invalid(format!(
            "the cluster size {cluster} may not be smaller than the block size {block_size}"
        )));
    }
    Ok(())
}

/// `mke2fs -i`: `invalid inode ratio (min 1024/max 67108864)`, i.e.
/// `EXT2_MIN_BLOCK_SIZE` to `EXT2_MAX_BLOCK_SIZE × 1024`.
fn validate_inode_ratio(ratio: u32) -> Result<u32> {
    const MIN: u32 = 1024;
    const MAX: u32 = 65536 * 1024;
    if !(MIN..=MAX).contains(&ratio) {
        return Err(Error::invalid(format!(
            "invalid inode ratio {ratio} (min {MIN}/max {MAX})"
        )));
    }
    Ok(ratio)
}

fn validate_inode_size(inode_size: u16, block_size: u32) -> Result<()> {
    if inode_size < 128 || !inode_size.is_power_of_two() {
        return Err(Error::invalid(format!(
            "inode size {inode_size} must be a power of two of at least 128"
        )));
    }
    if inode_size as u32 > block_size {
        return Err(Error::invalid(format!(
            "inode size {inode_size} exceeds the block size {block_size}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params::Profile;

    const MIB: u64 = 1024 * 1024;


    /// A device's sector size is the floor for the block size, and it changes
    /// the answer. Measured against real `mke2fs` on a 4 KiB-sector loop
    /// device: the same 256 MiB image gets 1 KiB blocks at 512-byte sectors
    /// and 4 KiB blocks at 4 KiB sectors.
    ///
    /// This is not academic. A storage engine exporting 4 KiB sectors — which
    /// is the common case for network-backed volumes — would otherwise be
    /// handed a filesystem it cannot write a block at a time.
    #[test]
    fn the_sector_size_raises_the_block_size() {
        let base = Params::new(Profile::Ext4);

        // 512-byte sectors: the size class decides, and 256 MiB is "small".
        let g = Geometry::compute(256 * MIB, &base.clone().sector_size(512)).unwrap();
        assert_eq!(g.block_size, 1024);
        assert_eq!(g.blocks_count, 262_144);

        // 4 KiB sectors: the floor wins.
        let g = Geometry::compute(256 * MIB, &base.clone().sector_size(4096)).unwrap();
        assert_eq!(g.block_size, 4096);
        assert_eq!(g.blocks_count, 65_536);

        // And a sector size larger than the class default for a big filesystem
        // changes nothing, because the default was already larger.
        let g = Geometry::compute(2048 * MIB, &base.clone().sector_size(4096)).unwrap();
        assert_eq!(g.block_size, 4096);
    }


    /// A consumer whose storage is neither a file nor a block device — a
    /// network-backed volume, say — cannot be probed, so it must be able to
    /// state its sector size. Both routes are checked here: the device
    /// reporting it, and `Params` overriding whatever the device said.
    #[test]
    fn the_sector_size_can_always_be_stated_explicitly() {
        // Params wins over anything the device reports.
        let g = Geometry::compute(
            256 * MIB,
            &Params::new(Profile::Ext4).sector_size(4096),
        )
        .unwrap();
        assert_eq!(g.block_size, 4096);

        // And downwards too, for a device that really is 512.
        let g = Geometry::compute(
            256 * MIB,
            &Params::new(Profile::Ext4).sector_size(512),
        )
        .unwrap();
        assert_eq!(g.block_size, 1024);
    }

    #[test]
    fn a_block_smaller_than_the_sector_is_refused() {
        let params = Params::new(Profile::Ext4).sector_size(4096).block_size(1024);
        let err = Geometry::compute(256 * MIB, &params).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("1024"), "{text}");
        assert!(text.contains("4096"), "{text}");
    }

    #[test]
    fn an_explicit_block_size_at_or_above_the_sector_is_allowed() {
        let params = Params::new(Profile::Ext4).sector_size(4096).block_size(4096);
        assert_eq!(
            Geometry::compute(256 * MIB, &params).unwrap().block_size,
            4096
        );
    }

    #[test]
    fn sparse_super_picks_groups_0_1_and_powers_of_3_5_7() {
        let f = Profile::Ext4.features();
        let supers: Vec<u32> = (0..100).filter(|&g| has_super_for(g, &f)).collect();
        assert_eq!(
            supers,
            vec![0, 1, 3, 5, 7, 9, 25, 27, 49, 81]
        );
    }

    #[test]
    fn sparse_super2_keeps_group_1_and_the_last_group_only() {
        // #23: `ext2fs_initialize`'s clamp / dedupe / sort of [1, ~0].
        assert_eq!(sparse_super2_backups(1), [0, 0]);
        assert_eq!(sparse_super2_backups(2), [0, 1]);
        assert_eq!(sparse_super2_backups(3), [1, 2]);
        assert_eq!(sparse_super2_backups(100), [1, 99]);
        let mut f = Profile::Ext4.features();
        f.compat |= CompatFeatures::SPARSE_SUPER2;
        let supers: Vec<u32> = (0..100).filter(|&g| has_super_in(g, 100, &f)).collect();
        assert_eq!(supers, vec![0, 1, 99]);
        assert!(has_super_in(0, 1, &f));
        assert!(!has_super_in(1, 1, &f));

        // The geometry, its superblock and the on-disk rule agree.
        let params = Params::new(Profile::Ext4).no_journal().features("sparse_super2");
        let g = Geometry::compute(1024 * MIB, &params).unwrap();
        assert_eq!(g.group_count, 8);
        assert_eq!(g.backup_bgs(), [1, 7]);
        let with: Vec<u32> = (0..8).filter(|&n| g.has_super(n)).collect();
        assert_eq!(with, vec![0, 1, 7]);
        let sb = superblock::Superblock {
            feature_compat: g.features.compat,
            feature_ro_compat: g.features.ro_compat,
            backup_bgs: g.backup_bgs(),
            ..Default::default()
        };
        assert!((0..8).all(|n| sb.group_has_super(n) == g.has_super(n)));
        // Without the flag s_backup_bgs stays zero.
        let classic = Geometry::compute(1024 * MIB, &Params::new(Profile::Ext4).no_journal()).unwrap();
        assert_eq!(classic.backup_bgs(), [0, 0]);
    }

    #[test]
    fn a_classic_copy_under_meta_bg_holds_first_meta_bg_blocks() {
        // #37: 64 GiB at 4 KiB blocks, 64bit: 512 groups, 8 descriptor
        // blocks. With first_meta_bg 3, each classic copy (superblock groups
        // of meta groups 0..2) holds 3 blocks, not 8; later meta groups keep
        // one block in their first, second and last group.
        let mut params = Params::new(Profile::Ext4).no_journal().features("meta_bg");
        params.first_meta_bg = Some(3);
        let g = Geometry::compute(64 * 1024 * MIB, &params).unwrap();
        assert!(g.meta_bg);
        assert_eq!((g.desc_blocks, g.first_meta_bg, g.old_desc_blocks()), (8, 3, 3));
        let size = g.meta_bg_size();
        for group in [0, 1, 3, 5, 7, 9, 25, 27, 49, 81] {
            assert!(g.meta_bg_of(group) < 3 || group >= 3 * size, "group {group}");
            if g.meta_bg_of(group) < 3 {
                assert_eq!(g.desc_blocks_in_group(group), 3, "group {group}");
            }
        }
        assert_eq!(g.desc_blocks_in_group(3 * size), 1);
        assert_eq!(g.desc_blocks_in_group(3 * size + 1), 1);
        assert_eq!(g.desc_blocks_in_group(3 * size + 2), 0);
        // first_meta_bg past the table: every block classic, none extra.
        params.first_meta_bg = Some(100);
        let g = Geometry::compute(64 * 1024 * MIB, &params).unwrap();
        assert_eq!(g.old_desc_blocks(), 8);
        assert_eq!(g.desc_blocks_in_group(1), 8);
    }

    #[test]
    fn without_sparse_super_every_group_has_one() {
        let mut f = Profile::Ext4.features();
        f.ro_compat.remove(RoCompatFeatures::SPARSE_SUPER);
        assert!((0..20).all(|g| has_super_for(g, &f)));
    }

    /// The numbers here are read straight off the golden 64 MiB ext4 reference
    /// produced by mke2fs 1.47.3 (`tests/golden/ext4-64m-nojournal.dump`).
    #[test]
    fn matches_the_golden_64mib_ext4_geometry() {
        let params = Params::new(Profile::Ext4).no_journal();
        let g = Geometry::compute(64 * MIB, &params).unwrap();

        assert_eq!(g.block_size, 1024);
        assert_eq!(g.blocks_count, 65536);
        assert_eq!(g.first_data_block, 1);
        assert_eq!(g.blocks_per_group, 8192);
        assert_eq!(g.inodes_count, 16384);
        assert_eq!(g.inodes_per_group, 2048);
        assert_eq!(g.inode_size, 256);
        assert_eq!(g.itable_blocks_per_group, 512);
        assert_eq!(g.group_count, 8);
        assert_eq!(g.desc_size, 64);
        assert_eq!(g.desc_blocks, 1);
        assert_eq!(g.reserved_gdt_blocks, 256);
        assert_eq!(g.r_blocks_count, 3276);
        assert_eq!(g.flex_bg_size(), 16);
    }

    /// Group 0 of the same reference: block bitmap 259, inode bitmap 267,
    /// inode table 275-786. With eight groups in one flex group, the eight
    /// block bitmaps occupy 259-266 and the eight inode bitmaps 267-274.
    #[test]
    fn matches_the_golden_flex_bg_table_placement() {
        let params = Params::new(Profile::Ext4).no_journal();
        let g = Geometry::compute(64 * MIB, &params).unwrap();

        assert_eq!(g.group(0).unwrap().block_bitmap, 259);
        assert_eq!(g.group(0).unwrap().inode_bitmap, 267);
        assert_eq!(g.group(0).unwrap().inode_table, 275);

        assert_eq!(g.group(1).unwrap().block_bitmap, 260);
        assert_eq!(g.group(1).unwrap().inode_bitmap, 268);
        assert_eq!(g.group(1).unwrap().inode_table, 275 + 512);

        assert_eq!(g.group(7).unwrap().block_bitmap, 266);
        assert_eq!(g.group(7).unwrap().inode_bitmap, 274);
        assert_eq!(g.group(7).unwrap().inode_table, 275 + 7 * 512);
    }

    #[test]
    fn group_boundaries_cover_the_filesystem_exactly() {
        let params = Params::new(Profile::Ext4).no_journal();
        let g = Geometry::compute(64 * MIB, &params).unwrap();
        let groups: Vec<_> = g.groups().map(|r| r.unwrap()).collect();

        assert_eq!(groups[0].first_block, 1);
        assert_eq!(groups[0].last_block, 8192);
        assert_eq!(groups[1].first_block, 8193);
        assert_eq!(groups.last().unwrap().last_block, g.blocks_count - 1);

        for pair in groups.windows(2) {
            assert_eq!(pair[0].last_block + 1, pair[1].first_block);
        }
    }

    #[test]
    fn a_last_flex_group_of_one_leaves_a_flex_sized_gap_as_mke2fs_does() {
        // #62, from `mke2fs -t ext4` 1.47.3 on files of these sizes. 4 MiB:
        // one 1 KiB-block group. 133 MiB: 17 groups, the last flex group
        // (group 16) alone. 64 MiB: 8 groups in one short flex group, packed.
        let params = Params::new(Profile::Ext4);
        let at = |size: u64, group: u32| {
            let g = Geometry::compute(size, &params).unwrap();
            let l = g.group(group).unwrap();
            (l.block_bitmap, l.inode_bitmap, l.inode_table)
        };
        assert_eq!(at(4 * MIB, 0), (34, 50, 66));
        assert_eq!(at(133 * MIB, 0).0, 260);
        assert_eq!(at(133 * MIB, 0).1, 276);
        assert_eq!(at(133 * MIB, 15), (275, 291, 8452));
        assert_eq!(at(133 * MIB, 16), (131_073, 131_089, 131_105));
        let (bb, ib, _) = at(64 * MIB, 0);
        assert_eq!(ib, bb + 8);
    }

    /// #12: `bigalloc` geometry against `mke2fs -t ext4 -O bigalloc [-C]`
    /// 1.47.3 on files of each size: block and inode counts, reserved and
    /// reserved-GDT blocks, clusters per group, the metadata's clusters
    /// (`s_overhead_clusters` less the journal's) and group 0's tables.
    #[test]
    fn bigalloc_geometry_matches_mke2fs() {
        const GIB: u64 = 1024 * MIB;
        // (size, -C, blocks, inodes, reserved, rsv GDT, clusters/group,
        //  groups, metadata clusters, group 0 (bb, ib, it))
        type Case = (u64, Option<u32>, u64, u32, u64, u16, u32, u32, u64, (u64, u64, u64));
        let cases: [Case; 6] = [
            (GIB, None, 262_144, 16_384, 13_107, 7, 32_768, 1, 579 - 512, (9, 25, 41)),
            (GIB, Some(16_384), 262_144, 65_536, 13_107, 31, 32_768, 2, 3091 - 2048, (33, 35, 37)),
            (8 * GIB, None, 2_097_152, 131_072, 104_857, 63, 32_768, 4, 1551 - 1024, (65, 69, 73)),
            (5 * GIB, None, 1_310_720, 81_936, 65_536, 39, 32_768, 3, 1350 - 1024, (41, 44, 47)),
            (64 * GIB, Some(1 << 20), 16_777_216, 65_536, 838_860, 7, 32_768, 2, 530 - 512, (9, 11, 13)),
            (3 * GIB, Some(1 << 20), 786_432, 3072, 39_321, 1, 32_768, 1, 65 - 64, (3, 19, 35)),
        ];
        for (size, cluster, blocks, inodes, reserved, rsv, cpg, groups, meta, g0) in cases {
            let mut params = Params::new(Profile::Ext4).features("bigalloc");
            if let Some(c) = cluster {
                params = params.cluster_size(c);
            }
            let name = format!("{} GiB -C {cluster:?}", size / GIB);
            let g = Geometry::compute(size, &params).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(g.block_size, 4096, "{name}");
            assert_eq!(1024u64 << g.log_cluster_size, cluster.unwrap_or(65_536) as u64, "{name}");
            assert_eq!(
                (g.blocks_count, g.inodes_count, g.r_blocks_count, g.reserved_gdt_blocks),
                (blocks, inodes, reserved, rsv),
                "{name}"
            );
            assert_eq!(g.clusters_per_group, cpg, "{name}");
            assert_eq!(g.blocks_per_group as u64, (cpg as u64) << g.cluster_bits(), "{name}");
            assert_eq!(g.group_count, groups, "{name}");
            assert_eq!(g.overhead_clusters().unwrap(), meta, "{name}");
            let l = g.group(0).unwrap();
            assert_eq!((l.block_bitmap, l.inode_bitmap, l.inode_table), g0, "{name}");
        }
    }

    #[test]
    fn a_cluster_size_is_refused_where_mke2fs_refuses_it() {
        const GIB: u64 = 1024 * MIB;
        // Without bigalloc; smaller than the block; past 512 MiB; and (here,
        // where mke2fs would round down) not a power of two.
        let plain = Params::new(Profile::Ext4).cluster_size(65_536);
        assert!(matches!(Geometry::compute(GIB, &plain), Err(Error::InvalidParams(_))));
        let big = Params::new(Profile::Ext4).features("bigalloc");
        for c in [2048, 1 << 30, 3 * 65_536] {
            let p = big.clone().cluster_size(c);
            assert!(
                matches!(Geometry::compute(GIB, &p), Err(Error::InvalidParams(_))),
                "-C {c} accepted"
            );
        }
        // bigalloc needs extents, as mke2fs refuses it without them.
        let p = big.clone().features("bigalloc,^extent");
        assert!(Geometry::compute(GIB, &p).is_err());
        // 1 KiB blocks: refused rather than laid out with the superblock in
        // block 1 of a filesystem whose first data block is 0.
        let p = big.clone().block_size(1024);
        assert!(matches!(Geometry::compute(GIB, &p), Err(Error::InvalidParams(_))));
        // A cluster equal to the block is a cluster ratio of one.
        let g = Geometry::compute(GIB, &big.clone().cluster_size(4096)).unwrap();
        assert_eq!((g.cluster_bits(), g.clusters_per_group), (0, g.blocks_per_group));
    }

    #[test]
    fn without_flex_bg_metadata_sits_in_its_own_group() {
        let params = Params::new(Profile::Ext2);
        let g = Geometry::compute(64 * MIB, &params).unwrap();
        assert_eq!(g.log_groups_per_flex, 0);

        for grp in g.groups().map(|r| r.unwrap()) {
            assert!(grp.block_bitmap >= grp.first_block);
            assert_eq!(grp.inode_bitmap, grp.block_bitmap + 1);
            assert_eq!(grp.inode_table, grp.block_bitmap + 2);
        }
    }

    #[test]
    fn geometry_is_computable_at_every_size_class() {
        const TIB: u64 = 1024 * 1024 * MIB;
        let cases: &[(u64, SizeType)] = &[
            (2 * MIB, SizeType::Floppy),
            (64 * MIB, SizeType::Small),
            (2 * 1024 * MIB, SizeType::Default),
            (2 * TIB, SizeType::Default),
            (8 * TIB, SizeType::Big),
            (12 * TIB, SizeType::Big),
            (32 * TIB, SizeType::Huge),
            (128 * TIB, SizeType::Huge),
        ];

        for &(size, expect_class) in cases {
            assert_eq!(SizeType::of(size), expect_class, "class for {size}");
            let params = Params::new(Profile::Ext4).no_journal();
            let g = Geometry::compute(size, &params)
                .unwrap_or_else(|e| panic!("geometry for {size} bytes: {e}"));

            assert_eq!(g.blocks_count, size / g.block_size as u64);
            assert!(g.group_count >= 1);
            assert!(g.inodes_per_group > 0);
            assert!(g.overhead_blocks() < g.blocks_count, "overhead at {size}");

            // The last group must fit, which is what compute() validates.
            let last = g.group(g.group_count - 1).unwrap();
            assert!(
                last.inode_table + g.itable_blocks_per_group as u64 <= g.blocks_count,
                "last inode table runs off the end at {size}"
            );
        }
    }

    /// 16 TiB of 4 KiB blocks is exactly 2^32 blocks — the point past which a
    /// block number no longer fits in the 32-bit fields, so `64bit` stops being
    /// optional.
    #[test]
    fn past_16tib_the_64bit_feature_is_required() {
        const TIB: u64 = 1024 * 1024 * MIB;

        // ext4 carries 64bit, so a 32 TiB filesystem is fine.
        let params = Params::new(Profile::Ext4).no_journal();
        let g = Geometry::compute(32 * TIB, &params).unwrap();
        assert_eq!(g.block_size, 4096);
        assert_eq!(g.blocks_count, 32 * TIB / 4096);
        assert!(g.blocks_count > u32::MAX as u64);
        assert_eq!(g.desc_size, 64);

        // Take 64bit away and the same size must be refused rather than
        // silently truncated to a filesystem a third the size.
        let params = Params::new(Profile::Ext4).no_journal().features("^64bit");
        let err = Geometry::compute(32 * TIB, &params).unwrap_err();
        assert!(
            matches!(err, Error::IncompatibleFeatures(ref m) if m.contains("64bit")),
            "unexpected error: {err}"
        );

        // Just under the boundary is fine without it.
        let params = Params::new(Profile::Ext4).no_journal().features("^64bit");
        let g = Geometry::compute(8 * TIB, &params).unwrap();
        assert_eq!(g.desc_size, 32);
        assert!(g.blocks_count <= u32::MAX as u64);
    }

    #[test]
    fn a_huge_filesystem_has_a_sane_group_count() {
        const TIB: u64 = 1024 * 1024 * MIB;
        let params = Params::new(Profile::Ext4).no_journal();
        let g = Geometry::compute(64 * TIB, &params).unwrap();

        // 4 KiB blocks, 32768 blocks per group.
        assert_eq!(g.blocks_per_group, 32768);
        assert_eq!(g.group_count, (64 * TIB / 4096 / 32768) as u32);
        assert_eq!(g.group_count, 524_288);

        // Placement of an arbitrary interior group is O(1), not a walk.
        let mid = g.group(g.group_count / 2).unwrap();
        assert!(mid.block_bitmap >= mid.first_block);
        assert!(mid.inode_table > mid.inode_bitmap);
    }

    /// Past roughly 200 TiB the group descriptor table outgrows three quarters
    /// of a block group, and `mke2fs` switches to `meta_bg`: one descriptor
    /// block per meta block group, kept near the groups it describes.
    #[test]
    fn beyond_the_threshold_meta_bg_turns_itself_on() {
        const TIB: u64 = 1024 * 1024 * MIB;
        let params = Params::new(Profile::Ext4).no_journal();

        // Below the threshold, the classic contiguous table. Past 2^32 − 1
        // blocks there is no resize inode at all (mke2fs clears it for a
        // 64bit filesystem that large), and none reserved (audit, batch 1).
        let small = Geometry::compute(128 * TIB, &params).unwrap();
        assert!(!small.meta_bg);
        assert!(!small.features.compat.contains(CompatFeatures::RESIZE_INODE));
        assert_eq!(small.reserved_gdt_blocks, 0);
        // At 2^32 blocks exactly it goes; one block short of that it stays.
        let at = Geometry::compute(16 * TIB, &params).unwrap();
        assert!(!at.features.compat.contains(CompatFeatures::RESIZE_INODE));
        let below = Geometry::compute(16 * TIB - 4096, &params).unwrap();
        assert!(below.features.compat.contains(CompatFeatures::RESIZE_INODE));

        // A more ordinary size does reserve them.
        let ordinary = Geometry::compute(64 * MIB, &params).unwrap();
        assert!(!ordinary.meta_bg);
        assert!(ordinary.reserved_gdt_blocks > 0);

        // Above it, meta_bg — and the resize inode goes, since there is no
        // longer a contiguous table for reserved blocks to extend.
        let huge = Geometry::compute(256 * TIB, &params).unwrap();
        assert!(huge.meta_bg);
        assert!(huge.features.incompat.contains(IncompatFeatures::META_BG));
        assert!(!huge.features.compat.contains(CompatFeatures::RESIZE_INODE));
        assert_eq!(huge.reserved_gdt_blocks, 0);
        assert_eq!(huge.first_meta_bg, 0);
    }

    /// Under meta_bg a descriptor block is kept in the first, second and last
    /// group of its meta block group, and nowhere else.
    #[test]
    fn meta_bg_keeps_three_copies_per_meta_group() {
        const TIB: u64 = 1024 * 1024 * MIB;
        let params = Params::new(Profile::Ext4).no_journal();
        let g = Geometry::compute(256 * TIB, &params).unwrap();

        let size = g.meta_bg_size();
        assert_eq!(size, 64, "4096-byte blocks of 64-byte descriptors");

        // First, second and last group of meta group 0.
        assert!(g.group_has_desc(0));
        assert!(g.group_has_desc(1));
        assert!(g.group_has_desc(size - 1));
        // And nothing in between.
        assert!(!g.group_has_desc(2));
        assert!(!g.group_has_desc(size / 2));

        // The same pattern in a later meta group.
        assert!(g.group_has_desc(size));
        assert!(g.group_has_desc(size + 1));
        assert!(g.group_has_desc(2 * size - 1));
        assert!(!g.group_has_desc(size + 2));

        // One block each, not the whole table.
        assert_eq!(g.desc_blocks_in_group(0), 1);
        assert_eq!(g.desc_blocks_in_group(1), 1);
        assert_eq!(g.desc_blocks_in_group(2), 0);

        // Which is the point: the classic layout would need this many.
        assert!(g.desc_blocks > 1000);
    }

    #[test]
    fn meta_bg_descriptor_blocks_sit_after_the_superblock_copy() {
        const TIB: u64 = 1024 * 1024 * MIB;
        let params = Params::new(Profile::Ext4).no_journal();
        let g = Geometry::compute(256 * TIB, &params).unwrap();

        // Group 0 has a superblock, so its descriptor block follows it.
        assert_eq!(g.desc_block_location(0), Some(g.group_first_block(0) + 1));
        assert_eq!(g.desc_block_location(1), Some(g.group_first_block(1) + 1));

        // The last group of meta group 0 is even, so it carries no superblock
        // backup and its descriptor block starts the group.
        let last = g.meta_bg_size() - 1;
        assert!(!g.has_super(last), "group {last} should have no superblock");
        assert_eq!(g.desc_block_location(last), Some(g.group_first_block(last)));

        assert_eq!(g.desc_block_location(2), None);
    }

    #[test]
    fn inode_ratio_follows_the_size_class() {
        const TIB: u64 = 1024 * 1024 * MIB;
        let mk = |size| {
            Geometry::compute(size, &Params::new(Profile::Ext4).no_journal()).unwrap()
        };
        // One inode per 4 KiB when small, per 16 KiB by default, per 32 KiB
        // when big, per 64 KiB when huge.
        assert_eq!(mk(64 * MIB).inodes_count, 64 * MIB as u32 / 4096);
        assert_eq!(mk(2048 * MIB).inodes_count, (2048 * MIB / 16384) as u32);
        assert_eq!(mk(12 * TIB).inodes_count, (12 * TIB / 32768) as u32);
        assert_eq!(mk(32 * TIB).inodes_count, (32 * TIB / 65536) as u32);
    }

    /// From 256 TiB the huge class's ratio asks for 2^32 inodes or more, one
    /// past what `s_inodes_count` holds. `mke2fs` caps the request at
    /// 2^32 − 1, then lowers inodes per group until the rounded total fits;
    /// it used to wrap to 0 and leave 8 inodes per group (#9).
    #[test]
    fn the_inode_count_is_capped_at_32_bits() {
        const TIB: u64 = 1024 * 1024 * MIB;
        let params = Params::new(Profile::Ext4).no_journal();

        // 2^21 groups; 2048 per group would be exactly 2^32, so the next whole
        // inode-table block down: 127 blocks of 16.
        let g = Geometry::compute(256 * TIB, &params).unwrap();
        assert_eq!(g.group_count, 1 << 21);
        assert_eq!(g.inodes_per_group, 2032);
        assert_eq!(g.itable_blocks_per_group, 127);
        assert_eq!(g.inodes_count, 2032 << 21);

        // 1 PiB: 2^23 groups, 512 per group would be 2^32; 496 it is.
        let g = Geometry::compute(1024 * TIB, &params).unwrap();
        assert_eq!(g.group_count, 1 << 23);
        assert_eq!(g.inodes_per_group, 496);
        assert_eq!(g.inodes_count, 496 << 23);

        // What real mke2fs 1.47.3 reports (`mke2fs -n -t ext4 img <size>`)
        // at each of these sizes, and at one that is not a power of two.
        for (tib, mke2fs) in [(256, 4_261_412_864), (300, 4_286_054_400), (1024, 4_160_749_568)] {
            let g = Geometry::compute(tib * TIB, &params).unwrap();
            assert_eq!(g.inodes_count, mke2fs, "{tib} TiB");
        }

        // An explicit ratio that stays under 2^32 is left alone.
        let g = Geometry::compute(256 * TIB, &params.clone().inode_ratio(1 << 20)).unwrap();
        assert_eq!(g.inodes_count, ((256 * TIB) >> 20) as u32);

        // Every size between keeps a full inode table per group, and never
        // drops below what group 0 must hold.
        for tib in [128, 192, 255, 256, 257, 300, 512, 1000] {
            let g = Geometry::compute(tib * TIB, &params).unwrap();
            assert!(g.inodes_per_group >= 64, "{tib} TiB: {}", g.inodes_per_group);
            assert_eq!(g.inodes_count as u64, g.inodes_per_group as u64 * g.group_count as u64);
        }
    }

    /// Without 64bit, `mke2fs` refuses an inode count past 32 bits rather than
    /// capping it.
    #[test]
    fn too_many_inodes_without_64bit_is_refused() {
        const TIB: u64 = 1024 * 1024 * MIB;
        let params = Params::new(Profile::Ext4)
            .no_journal()
            .features("^64bit")
            .inode_ratio(1024);
        let err = Geometry::compute(8 * TIB, &params).unwrap_err();
        assert!(err.to_string().contains("too many inodes"), "{err}");
    }

    /// Group 0 holds inodes 1 to 11 (12 with orphan_file); a layout that
    /// cannot is refused, not written with them spilling into group 1.
    #[test]
    fn group_0_must_hold_the_reserved_inodes() {
        // 1 KiB blocks of 1 KiB inodes: one inode per table block, so a small
        // request leaves 8 per group.
        let params = Params::new(Profile::Ext4)
            .no_journal()
            .block_size(1024)
            .inode_size(1024)
            .inodes_count(12);
        let err = Geometry::compute(64 * MIB, &params).unwrap_err();
        assert!(err.to_string().contains("group 0"), "{err}");
    }

    #[test]
    fn reserved_gdt_is_capped_at_one_indirect_block() {
        // 1 KiB blocks address 256 blocks through one indirect block, which is
        // the cap the golden reference hits.
        let params = Params::new(Profile::Ext4).no_journal();
        let g = Geometry::compute(64 * MIB, &params).unwrap();
        assert_eq!(g.reserved_gdt_blocks, 256);
        assert_eq!(g.reserved_gdt_blocks as u32, g.block_size / 4);
    }

    #[test]
    fn explicit_block_size_overrides_the_size_class() {
        let params = Params::new(Profile::Ext4).no_journal().block_size(4096);
        let g = Geometry::compute(64 * MIB, &params).unwrap();
        assert_eq!(g.block_size, 4096);
        assert_eq!(g.blocks_count, 16384);
        assert_eq!(g.first_data_block, 0);
        assert_eq!(g.blocks_per_group, 32768);
        assert_eq!(g.group_count, 1);
    }

    #[test]
    fn a_tiny_device_is_refused_rather_than_mangled() {
        let params = Params::new(Profile::Ext4).no_journal();
        assert!(Geometry::compute(8 * 1024, &params).is_err());
    }

    #[test]
    fn rejects_a_block_size_that_is_not_a_power_of_two() {
        let params = Params::new(Profile::Ext4).block_size(3000);
        assert!(Geometry::compute(64 * MIB, &params).is_err());
    }

    #[test]
    fn rejects_an_inode_larger_than_a_block() {
        let params = Params::new(Profile::Ext4)
            .block_size(1024)
            .inode_size(2048);
        assert!(Geometry::compute(64 * MIB, &params).is_err());
    }

    fn with_bpg(p: Params, n: u32) -> Params {
        Params { blocks_per_group: Some(n), ..p }
    }

    /// Finding `b149e6d4977b` (#47): `-g` and `-i` are bounded as real
    /// `mke2fs` 1.47.3 bounds them (each case checked with `mke2fs -n` on a
    /// 64 MiB image: the refusals are its refusals, the accepted values its
    /// accepted ones).
    #[test]
    fn blocks_per_group_is_bounded_by_the_bitmap() {
        let base = Params::new(Profile::Ext4).no_journal();
        for (bs, g) in [(1024, 16384), (1024, 8200), (4096, 32776), (1024, 248), (1024, 100), (1024, 260)] {
            let p = with_bpg(base.clone().block_size(bs), g);
            assert!(
                matches!(Geometry::compute(64 * MIB, &p), Err(Error::InvalidParams(_))),
                "-b {bs} -g {g} accepted"
            );
        }
        for (bs, g) in [(1024, 8192), (1024, 256), (4096, 32768), (4096, 1024)] {
            let p = with_bpg(base.clone().block_size(bs), g);
            let geom = Geometry::compute(64 * MIB, &p).unwrap();
            assert_eq!(geom.blocks_per_group, g, "-b {bs} -g {g}");
        }
        // 64 KiB blocks: 8 × blocksize is past EXT2_MAX_BLOCKS_PER_GROUP,
        // accepted and capped.
        let p = with_bpg(base.clone().block_size(65536), 65536 * 8);
        assert_eq!(Geometry::compute(1024 * MIB, &p).unwrap().blocks_per_group, 65528);
    }

    /// `mke2fs -T`: the usage types replace the size class, and the last
    /// type to set a value wins (`parse_fs_type`, `mke2fs.conf.in`).
    #[test]
    fn usage_types_replace_the_size_class() {
        let geom = |size: u64, t: Option<&str>| {
            let mut p = Params::new(Profile::Ext4);
            p.usage_types = t.map(str::to_string);
            Geometry::compute(size, &p).unwrap()
        };
        // 64 MiB is "small" (1 KiB blocks); -T default is [defaults]' 4 KiB.
        assert_eq!(geom(64 * MIB, None).block_size, 1024);
        assert_eq!(geom(64 * MIB, Some("default")).block_size, 4096);
        // 1 GiB: news is one inode per 4 KiB, largefile one per MiB.
        assert_eq!(geom(1024 * MIB, None).inodes_count, 65536);
        assert_eq!(geom(1024 * MIB, Some("news")).inodes_count, 262_144);
        assert_eq!(geom(1024 * MIB, Some("largefile")).inodes_count, 1024);
        assert_eq!(geom(1024 * MIB, Some("news,largefile")).inodes_count, 1024);
        assert_eq!(geom(1024 * MIB, Some("small")).block_size, 1024);
        assert_eq!(geom(1024 * MIB, Some("hurd")).inode_size, 128);
        // A name mke2fs.conf does not define is passed over.
        assert_eq!(geom(1024 * MIB, Some("nosuch")).inodes_count, 65536);
    }

    /// `mke2fs -m`: 0 to 50 percent; anything else (or not a number) is
    /// "invalid reserved blocks percent".
    #[test]
    fn reserved_percent_is_bounded_as_mke2fs_bounds_it() {
        for m in [-1.0, 50.5, 60.0, 150.0, f64::NAN, f64::INFINITY] {
            let mut p = Params::new(Profile::Ext4);
            p.reserved_percent = m;
            assert!(
                matches!(Geometry::compute(64 * MIB, &p), Err(Error::InvalidParams(_))),
                "-m {m} accepted"
            );
        }
        for m in [0.0, 5.0, 50.0] {
            let mut p = Params::new(Profile::Ext4);
            p.reserved_percent = m;
            assert!(Geometry::compute(64 * MIB, &p).is_ok(), "-m {m}");
        }
    }

    #[test]
    fn blocks_per_group_zero_is_the_default() {
        let base = Params::new(Profile::Ext4).no_journal();
        let default = Geometry::compute(64 * MIB, &base).unwrap();
        let zero = Geometry::compute(64 * MIB, &with_bpg(base.clone(), 0)).unwrap();
        assert_eq!(zero, default);
    }

    #[test]
    fn inode_ratio_is_bounded_as_mke2fs_bounds_it() {
        let base = Params::new(Profile::Ext4).no_journal();
        for r in [0, 512, 1023, 65536 * 1024 + 1] {
            let p = base.clone().inode_ratio(r);
            assert!(
                matches!(Geometry::compute(64 * MIB, &p), Err(Error::InvalidParams(_))),
                "-i {r} accepted"
            );
        }
        // mke2fs -n -i 1024 on 64 MiB (1 KiB blocks): 65536 inodes; -i 64 Mi
        // on 1 GiB (4 KiB blocks): 128. (At 64 MiB, -i 64 Mi gives mke2fs 8
        // inodes per group, which this formatter refuses on its own ground:
        // group 0 must hold the reserved inodes, #9.)
        let g = Geometry::compute(64 * MIB, &base.clone().inode_ratio(1024)).unwrap();
        assert_eq!(g.inodes_count, 65536);
        let g = Geometry::compute(1024 * MIB, &base.clone().inode_ratio(65536 * 1024)).unwrap();
        assert_eq!(g.inodes_count, 128);
    }

    #[test]
    fn a_four_kilobyte_sector_device_just_past_a_group_fits_as_mke2fs_fits_it() {
        // #29: the inode retry kept the block count trimmed for the old
        // group size, so 129 MiB at 4 KiB sectors was refused. Counts from
        // `mke2fs -n -t ext4 -b 4096` 1.47.3 on files of each size.
        //
        // The reserved count too: `ext2fs_initialize` rescales `mke2fs`'s 5 %
        // of the device only when it trims a short last group, and an inode
        // retry does not undo it, so 129 MiB reserves 1596 blocks, not 1651.
        let params = Params::new(Profile::Ext4).sector_size(4096);
        for (mib, blocks, inodes, reserved) in [
            (64u64, 16384u64, 16384u32, 819u64),
            (128, 32768, 32768, 1638),
            (129, 33024, 33024, 1596),
            (130, 33280, 33280, 1608),
            (131, 33536, 33536, 1620),
            (132, 33792, 33792, 1633),
            (257, 65792, 65808, 3218),
            (258, 66048, 66048, 3230),
            (261, 66816, 66816, 3268),
            (385, 98560, 98560, 4846),
            (386, 98816, 98816, 4858),
            (390, 99840, 99840, 4909),
            (513, 131072, 32832, 6553),
            (700, 179200, 44832, 8960),
            (1024, 262144, 262144 / 4, 13107),
        ] {
            let g = Geometry::compute(mib * MIB, &params)
                .unwrap_or_else(|e| panic!("{mib} MiB refused: {e}"));
            assert_eq!(g.block_size, 4096, "{mib} MiB");
            assert_eq!(
                (g.blocks_count, g.inodes_count, g.r_blocks_count),
                (blocks, inodes, reserved),
                "{mib} MiB"
            );
        }
        for mib in 64..=1024u64 {
            let g = Geometry::compute(mib * MIB, &params)
                .unwrap_or_else(|e| panic!("{mib} MiB refused: {e}"));
            assert!(g.blocks_count <= mib * MIB / 4096, "{mib} MiB");
        }
    }

    #[test]
    fn overhead_never_exceeds_the_filesystem() {
        for size in [16 * MIB, 64 * MIB, 256 * MIB, 1024 * MIB] {
            let params = Params::new(Profile::Ext4).no_journal();
            let g = Geometry::compute(size, &params).unwrap();
            assert!(g.overhead_blocks() < g.blocks_count, "size {size}");
        }
    }
}
