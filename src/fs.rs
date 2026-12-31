//! An opened filesystem.
//!
//! Everything above the raw device and below a particular task: decode the
//! superblock and group descriptors, find an inode, resolve a file's logical
//! block to a physical one through either an extent tree or the classic
//! indirect blocks, and walk a directory.
//!
//! [`crate::fsck`] checks with it and `fio.ext4.rs` reads and writes files with
//! it. Neither needs a kernel, a mount or a loop device.

#[cfg(not(feature = "std"))]
use alloc::{string::String, vec::Vec};

use crate::bytes::{get_u32, put_u32};
use crate::csum::{self, GroupDescCsum};
use crate::device::BlockDevice;
use crate::error::{Error, Result};
use crate::features::{IncompatFeatures, RoCompatFeatures};
use crate::structs::dirent::{self, DirEntry};
use crate::structs::extent::{self, Extent, ExtentHeader, ExtentIdx};
use crate::structs::group_desc::{bg_flags, GroupDesc};
use crate::structs::htree;
use crate::structs::inode::{iflags, Inode, N_BLOCKS, NDIR_BLOCKS};
use crate::structs::superblock::{Superblock, SUPERBLOCK_LEN, SUPERBLOCK_OFFSET};

/// What a block in a file's block map is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    /// A block of the file's contents.
    Data,
    /// A block of the map itself — an extent tree node or an indirect block.
    Metadata,
}

/// One block belonging to an inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockRef {
    /// Logical block within the file, for data blocks.
    pub logical: Option<u64>,
    /// Physical block on the device.
    pub physical: u64,
    /// Whether this block holds contents or map structure.
    pub kind: BlockKind,
}

/// Where a file's logical block lives, from [`Filesystem::map_block`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mapping {
    /// Physical block on the device.
    pub physical: u64,
    /// Whether the extent mapping it is unwritten (preallocated, never
    /// written): its contents read as zeroes, not as the device block.
    pub unwritten: bool,
}

impl Mapping {
    fn written(physical: u64) -> Self {
        Self {
            physical,
            unwritten: false,
        }
    }
}

/// An opened ext2/ext3/ext4 filesystem.
pub struct Filesystem<D: BlockDevice> {
    device: D,
    superblock: Superblock,
    group_descs: Vec<GroupDesc>,
    csum_scheme: GroupDescCsum,
    csum_seed: u32,
    /// The block of the superblock backup all this was read from.
    backup: Option<u64>,
    never_used: Vec<u32>,
    backup_descs_verified: bool,
}

/// A [`Filesystem`] without its device.
pub(crate) struct FsState {
    superblock: Superblock,
    group_descs: Vec<GroupDesc>,
    csum_scheme: GroupDescCsum,
    csum_seed: u32,
    backup: Option<u64>,
    never_used: Vec<u32>,
    backup_descs_verified: bool,
}

/// Every block size the format has (`EXT2_MIN_BLOCK_SIZE` to
/// `EXT2_MAX_BLOCK_SIZE`), the order `e2fsck` tries them in.
pub(crate) const BLOCK_SIZES: [u32; 7] = [1024, 2048, 4096, 8192, 16384, 32768, 65536];

fn no_backup(block: u64) -> Error {
    Error::corrupt(
        "superblock",
        format!("no usable superblock backup at block {block}"),
    )
}

impl<D: BlockDevice> Filesystem<D> {
    /// Open a filesystem, reading its superblock and group descriptors.
    pub async fn open(device: D) -> Result<Self> {
        // The block size is not known until the superblock has been read, and
        // a device is only promised I/O in whole sectors — so the first read
        // is every sector holding bytes 1024..2048, whatever the block turns
        // out to be. Byte 1024 on a 4 KiB-sector device is one sector in;
        // asked for on its own it is refused (fio.ext4.rs#4).
        let sector = u64::from(device.logical_sector_size().max(1));
        let span = (SUPERBLOCK_OFFSET + SUPERBLOCK_LEN as u64).next_multiple_of(sector);
        let mut head = vec![0u8; span as usize];
        device.read_at(0, &mut head).await?;
        let superblock = Superblock::decode(&head[SUPERBLOCK_OFFSET as usize..][..SUPERBLOCK_LEN])?;
        Self::with_superblock(device, superblock, None).await
    }

    /// Finish opening from a decoded superblock: refuse geometry nothing can
    /// walk (#41), then derive the checksum scheme and read the descriptors —
    /// from after `backup` when the superblock is the copy at that block.
    async fn with_superblock(
        device: D,
        superblock: Superblock,
        backup: Option<u64>,
    ) -> Result<Self> {
        superblock.check_geometry(Some(device.size()))?;
        let mut fs = Self {
            device,
            superblock,
            group_descs: Vec::new(),
            csum_scheme: GroupDescCsum::None,
            csum_seed: 0,
            backup,
            never_used: Vec::new(),
            backup_descs_verified: true,
        };
        fs.adopt_superblock();
        fs.load_group_descs().await?;
        Ok(fs)
    }

    /// Read the descriptors. Those of a backup were last written when the
    /// filesystem was made or resized, so what they say was never used may
    /// have been since: as `ext2fs_open2` does, the UNINIT flags and
    /// `itable_unused` are cleared, in memory, and the checksums follow (#68).
    async fn load_group_descs(&mut self) -> Result<()> {
        self.group_descs = self.read_group_descs().await?;
        self.never_used = Vec::new();
        self.backup_descs_verified = true;
        if self.backup.is_none() || self.csum_scheme == GroupDescCsum::None {
            return Ok(());
        }
        let ipg = self.superblock.inodes_per_group;
        let mut descs = core::mem::take(&mut self.group_descs);
        for (group, desc) in descs.iter_mut().enumerate() {
            if desc.checksum != self.group_desc_csum(group as u32, desc) {
                self.backup_descs_verified = false;
            }
            self.never_used.push(if desc.inode_uninit() {
                ipg
            } else {
                desc.itable_unused.min(ipg)
            });
            desc.flags &= !(bg_flags::BLOCK_UNINIT | bg_flags::INODE_UNINIT);
            desc.itable_unused = 0;
            desc.checksum = self.group_desc_csum(group as u32, desc);
        }
        self.group_descs = descs;
        Ok(())
    }

    /// The checksum `desc` should carry as group `group`'s descriptor.
    pub(crate) fn group_desc_csum(&self, group: u32, desc: &GroupDesc) -> u16 {
        let desc_size = self.superblock.desc_size() as usize;
        let mut buf = vec![0u8; desc_size];
        desc.encode_into(&mut buf, desc_size);
        csum::group_desc_csum(
            self.csum_scheme,
            self.csum_seed,
            &self.superblock.uuid,
            group,
            &buf,
        )
    }

    /// The checksum scheme and seed, from the superblock now held.
    fn adopt_superblock(&mut self) {
        self.csum_scheme = if self
            .superblock
            .feature_ro_compat
            .contains(RoCompatFeatures::METADATA_CSUM)
        {
            GroupDescCsum::Crc32c
        } else if self
            .superblock
            .feature_ro_compat
            .contains(RoCompatFeatures::GDT_CSUM)
        {
            GroupDescCsum::Crc16
        } else {
            GroupDescCsum::None
        };
        self.csum_seed = self.superblock.csum_seed();
    }

    /// Read the superblock and the group descriptors again, from the device:
    /// the primary's, or for a filesystem opened from a backup, that backup's.
    ///
    /// For after something has rewritten them underneath this handle — a
    /// journal replay does, since the superblock and descriptor blocks are
    /// journalled metadata like any other. `e2fsck` closes and reopens the
    /// filesystem at the same point, with the same superblock.
    pub async fn reload(&mut self) -> Result<()> {
        let superblock = match self.backup {
            None => Superblock::decode(&self.read_superblock_raw().await?)?,
            Some(block) => Self::read_backup_superblock(&self.device, block, self.block_size())
                .await
                .ok_or_else(|| no_backup(block))?,
        };
        superblock.check_geometry(Some(self.device.size()))?;
        self.superblock = superblock;
        self.adopt_superblock();
        self.load_group_descs().await
    }

    /// Open using a superblock backup rather than the primary, with the group
    /// descriptors that follow that backup.
    ///
    /// What `e2fsck -b` does when the primary is unreadable. The block size
    /// is not known until a superblock is read, so every size a backup at
    /// that block number could have is tried;
    /// [`Self::open_with_backup_at`] takes it when it is known.
    pub async fn open_with_backup(device: D, backup_block: u64) -> Result<Self> {
        for block_size in BLOCK_SIZES {
            if let Some(sb) = Self::read_backup_superblock(&device, backup_block, block_size).await
            {
                return Self::with_superblock(device, sb, Some(backup_block)).await;
            }
        }
        Err(no_backup(backup_block))
    }

    /// [`Self::open_with_backup`] for one block size: `e2fsck -b BLOCK -B SIZE`.
    pub async fn open_with_backup_at(
        device: D,
        backup_block: u64,
        block_size: u32,
    ) -> Result<Self> {
        let sb = Self::read_backup_superblock(&device, backup_block, block_size)
            .await
            .ok_or_else(|| no_backup(backup_block))?;
        Self::with_superblock(device, sb, Some(backup_block)).await
    }

    /// The superblock copy at `block`, if there is a usable one for blocks of
    /// `block_size`. A block is never smaller than the device's sector, and
    /// the copy is read as a whole block, the one unit every device accepts.
    async fn read_backup_superblock(
        device: &D,
        block: u64,
        block_size: u32,
    ) -> Option<Superblock> {
        if block == 0 || block_size < device.logical_sector_size() {
            return None;
        }
        let at = block.checked_mul(block_size as u64)?;
        if at.checked_add(block_size as u64)? > device.size() {
            return None;
        }
        let mut buf = vec![0u8; block_size as usize];
        device.read_at(at, &mut buf).await.ok()?;
        let sb = Superblock::decode(&buf[..SUPERBLOCK_LEN]).ok()?;
        // Geometry first: the block size of a corrupt copy is not even
        // computable (#41).
        (sb.check_geometry(None).is_ok() && sb.block_size() == block_size).then_some(sb)
    }

    /// The backup this filesystem was opened from, or took its superblock and
    /// descriptors from since: its block number.
    pub fn backup_block(&self) -> Option<u64> {
        self.backup
    }

    /// Whether the descriptors read from a backup all carried the checksum
    /// they should, before their stale fields were cleared.
    pub(crate) fn backup_descs_verified(&self) -> bool {
        self.backup_descs_verified
    }

    /// Inodes at the end of `group` that the backup's descriptor says were
    /// never used. Its table there may never have been written (lazy
    /// initialisation), or may hold inodes made since. 0 without a backup.
    pub(crate) fn never_used(&self, group: u32) -> u32 {
        self.never_used.get(group as usize).copied().unwrap_or(0)
    }

    /// Everything but the device, for [`Self::adopt`].
    pub(crate) fn into_state(self) -> FsState {
        FsState {
            superblock: self.superblock,
            group_descs: self.group_descs,
            csum_scheme: self.csum_scheme,
            csum_seed: self.csum_seed,
            backup: self.backup,
            never_used: self.never_used,
            backup_descs_verified: self.backup_descs_verified,
        }
    }

    /// Go on with the superblock and descriptors another handle on the same
    /// device read. Writes nothing.
    pub(crate) fn adopt(&mut self, state: FsState) {
        self.superblock = state.superblock;
        self.group_descs = state.group_descs;
        self.csum_scheme = state.csum_scheme;
        self.csum_seed = state.csum_seed;
        self.backup = state.backup;
        self.never_used = state.never_used;
        self.backup_descs_verified = state.backup_descs_verified;
    }
}

impl<D: BlockDevice> Filesystem<D> {
    /// The superblock.
    pub fn superblock(&self) -> &Superblock {
        &self.superblock
    }

    /// The superblock, mutably. Call [`Self::flush_superblock`] to persist it.
    pub fn superblock_mut(&mut self) -> &mut Superblock {
        &mut self.superblock
    }

    /// The device underneath.
    pub fn device(&self) -> &D {
        &self.device
    }

    /// Group descriptors.
    pub fn group_descs(&self) -> &[GroupDesc] {
        &self.group_descs
    }

    /// Group descriptors, mutably. Call [`Self::flush_group_descs`] to persist.
    pub fn group_descs_mut(&mut self) -> &mut Vec<GroupDesc> {
        &mut self.group_descs
    }

    /// Block size in bytes.
    pub fn block_size(&self) -> u32 {
        self.superblock.block_size()
    }

    /// Number of block groups.
    pub fn group_count(&self) -> u32 {
        self.superblock.group_count()
    }

    /// The checksum scheme in use.
    pub fn csum_scheme(&self) -> GroupDescCsum {
        self.csum_scheme
    }

    /// The metadata checksum seed.
    pub fn csum_seed(&self) -> u32 {
        self.csum_seed
    }

    /// Whether this filesystem carries crc32c metadata checksums.
    pub fn has_metadata_csum(&self) -> bool {
        self.csum_scheme == GroupDescCsum::Crc32c
    }

    /// Whether inodes use extent trees rather than indirect blocks.
    pub fn uses_extents(&self) -> bool {
        self.superblock
            .feature_incompat
            .contains(IncompatFeatures::EXTENTS)
    }

    /// Byte offset of a block.
    pub fn block_offset(&self, block: u64) -> u64 {
        block * self.block_size() as u64
    }

    /// Read one block.
    pub async fn read_block(&self, block: u64) -> Result<Vec<u8>> {
        if block >= self.superblock.blocks_count {
            return Err(Error::corrupt(
                "block pointer",
                format!(
                    "block {block} is past the end of the {}-block filesystem",
                    self.superblock.blocks_count
                ),
            ));
        }
        let mut buf = vec![0u8; self.block_size() as usize];
        self.device.read_at(self.block_offset(block), &mut buf).await?;
        Ok(buf)
    }

    /// Write one block.
    pub async fn write_block(&self, block: u64, buf: &[u8]) -> Result<()> {
        self.device.write_at(self.block_offset(block), buf).await
    }

    /// Read the group descriptor table.
    ///
    /// Under meta_bg the table is not contiguous: each meta block group keeps
    /// its own descriptor block near the groups it describes, so the table is
    /// gathered a block at a time rather than read in one go.
    async fn read_group_descs(&self) -> Result<Vec<GroupDesc>> {
        let sb = &self.superblock;
        let desc_size = sb.desc_size() as usize;
        let group_count = sb.group_count();
        let block_size = sb.block_size() as usize;
        let desc_per_block = (block_size / desc_size) as u32;
        let meta_bg = sb
            .feature_incompat
            .contains(IncompatFeatures::META_BG);

        let desc_blocks = group_count.div_ceil(desc_per_block);
        // `ext2fs_descriptor_block_loc2`: blocks below `first_meta_bg` (all of
        // them without meta_bg) are the classic table after group 0's
        // superblock; each later one lives in its own meta block group.
        let old_desc_blocks = if meta_bg {
            sb.first_meta_bg.min(desc_blocks)
        } else {
            desc_blocks
        };
        let mut raw = vec![0u8; desc_blocks as usize * block_size];

        if old_desc_blocks > 0 {
            let gdt_block = self.backup.unwrap_or(sb.first_data_block as u64) + 1;
            self.device
                .read_at(
                    self.block_offset(gdt_block),
                    &mut raw[..old_desc_blocks as usize * block_size],
                )
                .await?;
        }
        for meta in old_desc_blocks..desc_blocks {
            // The block lives in the meta group's first group, after that
            // group's superblock copy if it has one; a backup open reads the
            // copy in the second group.
            let at = match self.backup {
                None => sb.descriptor_block_loc(meta),
                Some(backup) => sb.backup_descriptor_block_loc(meta, backup),
            };
            let start = meta as usize * block_size;
            self.device
                .read_at(self.block_offset(at), &mut raw[start..start + block_size])
                .await?;
        }

        Ok((0..group_count as usize)
            .map(|g| GroupDesc::decode(&raw[g * desc_size..], desc_size))
            .collect())
    }

    /// Where an inode lives: its group, block and byte offset within it.
    pub fn inode_location(&self, inum: u32) -> Result<(u32, u64, usize)> {
        let sb = &self.superblock;
        if inum == 0 || inum > sb.inodes_count {
            return Err(Error::corrupt(
                "inode number",
                format!("inode {inum} is outside 1..={}", sb.inodes_count),
            ));
        }
        let index = inum - 1;
        let group = index / sb.inodes_per_group;
        let within = (index % sb.inodes_per_group) as u64;
        let desc = self
            .group_descs
            .get(group as usize)
            .ok_or_else(|| Error::corrupt("group descriptor", format!("no group {group}")))?;

        let byte = within * sb.inode_size as u64;
        let block = desc.inode_table + byte / sb.block_size() as u64;
        let offset = (byte % sb.block_size() as u64) as usize;
        Ok((group, block, offset))
    }

    /// Read an inode.
    pub async fn read_inode(&self, inum: u32) -> Result<Inode> {
        let raw = self.read_inode_raw(inum).await?;
        Inode::decode(&raw, self.superblock.inode_size as usize)
    }

    /// Read an inode's raw bytes, as they are on disk.
    ///
    /// The device sees a read of the inode-table block the inode lives in:
    /// every read and write this type issues is a whole block at a block
    /// boundary, which is the one unit a device is promised to accept.
    pub async fn read_inode_raw(&self, inum: u32) -> Result<Vec<u8>> {
        let (_, block, offset) = self.inode_location(inum)?;
        let inode_size = self.superblock.inode_size as usize;
        let table_block = self.read_block(block).await?;
        Ok(table_block[offset..offset + inode_size].to_vec())
    }

    /// Write an inode, stamping its checksum.
    ///
    /// The inode-table block is read, the inode patched into it and the block
    /// written back — the unit the kernel's buffer head works in. The inodes
    /// sharing that block are carried through unchanged, so two writers must
    /// not update inodes of one block concurrently.
    pub async fn write_inode(&self, inum: u32, inode: &Inode) -> Result<()> {
        let (_, block, offset) = self.inode_location(inum)?;
        let inode_size = self.superblock.inode_size as usize;
        let encoded = inode.encode_with_csum(
            inode_size,
            self.has_metadata_csum(),
            self.csum_seed,
            inum,
        );
        let mut table_block = self.read_block(block).await?;
        table_block[offset..offset + inode_size].copy_from_slice(&encoded);
        self.write_block(block, &table_block).await
    }

    /// Where the primary superblock sits: its block, and its offset within it.
    ///
    /// Block 1 and offset 0 on a 1 KiB filesystem; block 0 and offset 1024 on
    /// anything larger.
    fn superblock_location(&self) -> (u64, usize) {
        let block_size = self.block_size() as u64;
        (
            SUPERBLOCK_OFFSET / block_size,
            (SUPERBLOCK_OFFSET % block_size) as usize,
        )
    }

    /// The block holding the primary superblock, straight from the device.
    ///
    /// Not [`read_block`](Self::read_block): that checks the block against the
    /// superblock's own `blocks_count`, and the superblock must stay readable
    /// and writable whatever it claims about the filesystem — a repair, or a
    /// golden being stamped, is exactly when the count may be wrong. The
    /// device bounds the read.
    async fn read_superblock_holder(&self) -> Result<(u64, usize, Vec<u8>)> {
        let (block, offset) = self.superblock_location();
        let mut holder = vec![0u8; self.block_size() as usize];
        self.device
            .read_at(self.block_offset(block), &mut holder)
            .await?;
        Ok((block, offset, holder))
    }

    /// The primary superblock's bytes as they are on the device, read as the
    /// block that holds them.
    pub async fn read_superblock_raw(&self) -> Result<[u8; SUPERBLOCK_LEN]> {
        let (_, offset, holder) = self.read_superblock_holder().await?;
        let mut buf = [0u8; SUPERBLOCK_LEN];
        buf.copy_from_slice(&holder[offset..offset + SUPERBLOCK_LEN]);
        Ok(buf)
    }

    /// Write the primary superblock back.
    ///
    /// Written as the whole block it lives in, with the rest of that block —
    /// the boot area, on a filesystem with blocks larger than 1 KiB — carried
    /// through unchanged.
    pub async fn flush_superblock(&self) -> Result<()> {
        let (block, offset, mut holder) = self.read_superblock_holder().await?;
        let out = &mut holder[offset..offset + SUPERBLOCK_LEN];
        if self.superblock.block_group_nr == 0 {
            self.superblock.encode_into(out);
        } else {
            // Read from a backup, which names its own group; `ext2fs_flush2`
            // writes the primary as group 0's.
            let mut primary = self.superblock.clone();
            primary.block_group_nr = 0;
            primary.encode_into(out);
        }
        self.device
            .write_at(self.block_offset(block), &holder)
            .await
    }

    /// Write the group descriptor table back, to the primary and every backup.
    pub async fn flush_group_descs(&self) -> Result<()> {
        self.write_group_descs(false).await
    }

    /// Write the group descriptor table back to the primary copy only, as
    /// `e2fsck` writes under `EXT2_FLAG_MASTER_SB_ONLY`: the backups are left
    /// as they were, for a later full repair or `resize2fs` to refresh.
    pub async fn flush_primary_group_descs(&self) -> Result<()> {
        self.write_group_descs(true).await
    }

    /// Write the descriptor table where [`Self::read_group_descs`] reads it,
    /// as `ext2fs_flush2` does (`ext2fs_super_and_bgd_loc2` for the places):
    ///
    /// - the classic table — every block without meta_bg, the blocks below
    ///   `first_meta_bg` with it — after the superblock of each group that
    ///   has one and whose meta block group is below `first_meta_bg`; with
    ///   `primary_only`, group 0's alone;
    /// - under meta_bg, each later block to the first, second and last group
    ///   of its own meta block group, after that group's superblock copy.
    ///   `ext2fs_flush2` writes these three under `EXT2_FLAG_MASTER_SB_ONLY`
    ///   too, so `primary_only` does not narrow them.
    ///
    /// Writing the whole table after every backup superblock under meta_bg
    /// put every block past the first over the group's bitmaps and inode
    /// table (#33). Meta block groups' blocks are encoded one at a time, so a
    /// flush holds one block of them, not the table (512 MiB at 1 PiB).
    async fn write_group_descs(&self, primary_only: bool) -> Result<()> {
        let sb = &self.superblock;
        let group_count = sb.group_count();
        let dpb = self.desc_per_block();
        let desc_blocks = group_count.div_ceil(dpb);
        let meta_bg = self.meta_bg();
        let old_desc_blocks = if meta_bg {
            sb.first_meta_bg.min(desc_blocks)
        } else {
            desc_blocks
        };

        if old_desc_blocks > 0 {
            let raw = self.encode_desc_blocks(0, old_desc_blocks);
            for group in 0..group_count {
                if primary_only && group > 0 {
                    break;
                }
                if meta_bg && group / dpb >= sb.first_meta_bg {
                    break;
                }
                if !self.group_has_super(group) {
                    continue;
                }
                let at = self.group_first_block(group) + 1;
                self.device.write_at(self.block_offset(at), &raw).await?;
            }
        }

        for meta in old_desc_blocks..desc_blocks {
            let raw = self.encode_desc_blocks(meta, 1);
            let base = meta * dpb;
            for group in [base, base + 1, base + dpb - 1] {
                if group >= group_count {
                    continue;
                }
                let at = self.group_first_block(group) + self.group_has_super(group) as u64;
                self.device.write_at(self.block_offset(at), &raw).await?;
            }
        }
        Ok(())
    }

    /// Descriptor blocks `first..first + count`, encoded with their
    /// checksums, the tail of the last one zero.
    fn encode_desc_blocks(&self, first: u32, count: u32) -> Vec<u8> {
        let sb = &self.superblock;
        let desc_size = sb.desc_size() as usize;
        let dpb = self.desc_per_block() as usize;
        let mut raw = vec![0u8; count as usize * sb.block_size() as usize];
        let start = first as usize * dpb;
        let end = ((first + count) as usize * dpb).min(self.group_descs.len());
        for g in start..end {
            self.group_descs[g].encode_with_csum(
                &mut raw[(g - start) * desc_size..],
                desc_size,
                self.csum_scheme,
                self.csum_seed,
                &sb.uuid,
                g as u32,
            );
        }
        raw
    }

    /// Whether descriptors are distributed per meta block group.
    pub fn meta_bg(&self) -> bool {
        self.superblock
            .feature_incompat
            .contains(IncompatFeatures::META_BG)
    }

    /// Group descriptors that fit in one block.
    pub fn desc_per_block(&self) -> u32 {
        self.block_size() / self.superblock.desc_size() as u32
    }

    /// Whether `group` stores a copy of a descriptor block.
    ///
    /// Under meta_bg that is the first, second and last group of each meta
    /// block group — not every group that carries a superblock backup. A
    /// checker that assumes the two coincide counts a block too many in every
    /// backup group that is not also a descriptor group.
    pub fn group_has_desc(&self, group: u32) -> bool {
        if !self.meta_bg() || group / self.desc_per_block() < self.superblock.first_meta_bg {
            return self.group_has_super(group);
        }
        let size = self.desc_per_block();
        let within = group % size;
        within == 0 || within == 1 || within == size - 1
    }

    /// Descriptor blocks stored in `group`.
    pub fn desc_blocks_in_group(&self, group: u32) -> u32 {
        if !self.group_has_desc(group) {
            return 0;
        }
        if !self.meta_bg() {
            self.superblock.gdt_blocks() + self.superblock.reserved_gdt_blocks as u32
        } else if group / self.desc_per_block() < self.superblock.first_meta_bg {
            // `old_desc_blocks`: under meta_bg only the blocks before
            // `first_meta_bg` are classic (#37).
            self.superblock.first_meta_bg.min(self.superblock.gdt_blocks())
        } else {
            1
        }
    }

    /// Blocks at the front of `group` holding its superblock copy and
    /// descriptors.
    pub fn super_overhead(&self, group: u32) -> u32 {
        self.group_has_super(group) as u32 + self.desc_blocks_in_group(group)
    }

    /// Whether a group carries a superblock backup.
    pub fn group_has_super(&self, group: u32) -> bool {
        self.superblock.group_has_super(group)
    }

    /// Walk every block an inode owns, contents and map structure alike.
    ///
    /// Iterative rather than recursive: an extent tree or a triple indirect
    /// chain is only a few levels deep, but a corrupt one can claim otherwise,
    /// and a checker must not blow its own stack on the filesystem it is
    /// inspecting.
    pub async fn walk_blocks(
        &self,
        inode: &Inode,
        mut visit: impl FnMut(BlockRef),
    ) -> Result<()> {
        if inode.flags & iflags::INLINE_DATA != 0 {
            // The contents live in i_block itself; there are no blocks.
            return Ok(());
        }
        if !inode.has_block_map() {
            // A device, FIFO, socket or fast symlink keeps something other
            // than block pointers in i_block.
            return Ok(());
        }
        if inode.uses_extents() {
            self.walk_extents(inode, &mut visit).await
        } else {
            self.walk_indirect(inode, &mut visit).await
        }
    }

    async fn walk_extents(
        &self,
        inode: &Inode,
        visit: &mut impl FnMut(BlockRef),
    ) -> Result<()> {
        // (buffer, node capacity in bytes, the depth it must have: `None` for
        // the root). The depth falls by one per level and the root's is at
        // most EXT4_MAX_EXTENT_DEPTH, so an index pointing back up the tree
        // is refused and the stack holds at most five nodes' children
        // (`ext2fs_extent_get` EXTENT_DOWN).
        let mut stack: Vec<(Vec<u8>, usize, Option<u16>)> =
            vec![(inode.block.to_vec(), extent::INLINE_LEN, None)];
        let mut guard = 0u32;

        while let Some((node, space, want)) = stack.pop() {
            guard += 1;
            if guard > 1_000_000 {
                return Err(Error::corrupt(
                    "extent tree",
                    "walk did not terminate; the tree is probably cyclic",
                ));
            }
            let header = ExtentHeader::decode(&node)?;
            check_extent_depth(header.depth, want)?;
            let max = ExtentHeader::max_entries(space, false);
            if header.entries > max {
                return Err(Error::corrupt(
                    "extent header",
                    format!("{} entries claimed, only {max} fit", header.entries),
                ));
            }

            for i in 0..header.entries as usize {
                let at = extent::HEADER_LEN + i * extent::ENTRY_LEN;
                if header.depth == 0 {
                    let ext = Extent::decode(&node[at..at + extent::ENTRY_LEN]);
                    for k in 0..ext.effective_len() as u64 {
                        visit(BlockRef {
                            logical: Some(ext.block as u64 + k),
                            physical: ext.start + k,
                            kind: BlockKind::Data,
                        });
                    }
                } else {
                    let idx = ExtentIdx::decode(&node[at..at + extent::ENTRY_LEN]);
                    visit(BlockRef {
                        logical: None,
                        physical: idx.leaf,
                        kind: BlockKind::Metadata,
                    });
                    let child = self.read_block(idx.leaf).await?;
                    stack.push((child, self.block_size() as usize, Some(header.depth - 1)));
                }
            }
        }
        Ok(())
    }

    /// Every extent-tree node this inode keeps in a block of its own whose
    /// checksum does not match its contents.
    ///
    /// The root in `i_block` is not one of them: it carries no tail, because
    /// the inode's own checksum already covers it. A node that lives in a
    /// block of its own ends with an `ext4_extent_tail` at
    /// `EXT4_EXTENT_TAIL_OFFSET`, and both the kernel and `e2fsck` verify it
    /// before trusting a single entry in the node — the kernel refusing the
    /// file with EIO when it does not match.
    ///
    /// A checker that only walks the tree cannot see a tail written in the
    /// wrong place, because it reads the entries it wrote and never looks at
    /// the four bytes after them. That is how a filesystem no foreign reader
    /// would accept passed a clean check here (mkfs.ext4.rs#1,
    /// fio.ext4.rs#2). Reading them is the whole point of this.
    pub async fn bad_extent_checksums(&self, inode: &Inode, inum: u32) -> Result<Vec<u64>> {
        if !self.has_metadata_csum()
            || !inode.uses_extents()
            || !inode.has_block_map()
            || inode.flags & iflags::INLINE_DATA != 0
        {
            return Ok(Vec::new());
        }

        let mut bad = Vec::new();
        // (node bytes, the block it came from — `None` for the inline root —
        // and the depth it must have), bounded as `walk_extents` is.
        let mut stack: Vec<(Vec<u8>, Option<u64>, Option<u16>)> =
            vec![(inode.block.to_vec(), None, None)];
        let mut guard = 0u32;

        while let Some((node, from, want)) = stack.pop() {
            guard += 1;
            if guard > 1_000_000 {
                return Err(Error::corrupt(
                    "extent tree",
                    "walk did not terminate; the tree is probably cyclic",
                ));
            }
            let header = ExtentHeader::decode(&node)?;
            check_extent_depth(header.depth, want)?;

            if let Some(block) = from {
                let at = extent::tail_offset(header.max);
                if at + extent::TAIL_LEN > node.len() {
                    // `max` puts the tail past the end of its own block, so
                    // there is nowhere valid for it to be.
                    bad.push(block);
                } else {
                    let want = csum::extent_block_csum(
                        self.csum_seed,
                        inum,
                        inode.generation,
                        &node[..at],
                    );
                    if get_u32(&node, at) != want {
                        bad.push(block);
                    }
                }
            }

            if header.depth == 0 {
                continue;
            }

            let space = match from {
                None => extent::INLINE_LEN,
                Some(_) => self.block_size() as usize,
            };
            let max = ExtentHeader::max_entries(space, false);
            if header.entries > max {
                return Err(Error::corrupt(
                    "extent header",
                    format!("{} entries claimed, only {max} fit", header.entries),
                ));
            }
            for i in 0..header.entries as usize {
                let at = extent::HEADER_LEN + i * extent::ENTRY_LEN;
                let idx = ExtentIdx::decode(&node[at..at + extent::ENTRY_LEN]);
                let child = self.read_block(idx.leaf).await?;
                stack.push((child, Some(idx.leaf), Some(header.depth - 1)));
            }
        }
        Ok(bad)
    }

    async fn walk_indirect(
        &self,
        inode: &Inode,
        visit: &mut impl FnMut(BlockRef),
    ) -> Result<()> {
        let per_block = (self.block_size() / 4) as u64;
        let pointers = inode.block_pointers();

        let mut logical = 0u64;
        for &p in pointers.iter().take(NDIR_BLOCKS) {
            if p != 0 {
                visit(BlockRef {
                    logical: Some(logical),
                    physical: p as u64,
                    kind: BlockKind::Data,
                });
            }
            logical += 1;
        }

        // Levels 1, 2 and 3 of indirection, each expanding the one above.
        for (slot, depth) in [(NDIR_BLOCKS, 1usize), (NDIR_BLOCKS + 1, 2), (NDIR_BLOCKS + 2, 3)] {
            let root = pointers[slot] as u64;
            if root == 0 {
                logical += per_block.pow(depth as u32);
                continue;
            }
            visit(BlockRef {
                logical: None,
                physical: root,
                kind: BlockKind::Metadata,
            });
            logical = self
                .walk_indirect_level(root, depth, logical, per_block, visit)
                .await?;
        }
        Ok(())
    }

    /// Expand one indirect block, returning the next logical block number.
    async fn walk_indirect_level(
        &self,
        block: u64,
        depth: usize,
        start_logical: u64,
        per_block: u64,
        visit: &mut impl FnMut(BlockRef),
    ) -> Result<u64> {
        // An explicit stack of (block, depth, logical base) rather than
        // recursion, which async makes awkward and a corrupt tree makes unsafe.
        let mut logical = start_logical;
        let mut stack = vec![(block, depth, start_logical)];

        while let Some((blk, d, base)) = stack.pop() {
            let buf = self.read_block(blk).await?;
            let span = per_block.pow((d - 1) as u32);
            for i in 0..per_block {
                let entry = get_u32(&buf, (i * 4) as usize) as u64;
                let child_base = base + i * span;
                if entry == 0 {
                    continue;
                }
                if d == 1 {
                    visit(BlockRef {
                        logical: Some(child_base),
                        physical: entry,
                        kind: BlockKind::Data,
                    });
                } else {
                    visit(BlockRef {
                        logical: None,
                        physical: entry,
                        kind: BlockKind::Metadata,
                    });
                    stack.push((entry, d - 1, child_base));
                }
            }
            logical = logical.max(base + per_block * span);
        }
        Ok(logical)
    }

    /// Resolve a file's logical block to the physical block allocated to it,
    /// if any.
    ///
    /// This is the allocation, written or not: an unwritten (preallocated)
    /// extent's block is answered like any other, because a writer filling it
    /// and a checker claiming it both need that block. Whoever reads the
    /// *contents* wants [`Self::map_block`], since an unwritten block reads
    /// as zeroes whatever the device holds there.
    pub async fn resolve_block(&self, inode: &Inode, logical: u64) -> Result<Option<u64>> {
        Ok(self.map_block(inode, logical).await?.map(|m| m.physical))
    }

    /// Resolve a file's logical block to its physical block and whether the
    /// extent mapping it is unwritten.
    ///
    /// An unwritten block reads as zeroes: its device block may still hold a
    /// deleted file's data (#41, finding 24146537d73e). A block map
    /// (indirect) inode has no unwritten blocks.
    pub async fn map_block(&self, inode: &Inode, logical: u64) -> Result<Option<Mapping>> {
        if !inode.has_block_map() {
            return Ok(None);
        }
        if inode.uses_extents() {
            return self.resolve_extent(inode, logical).await;
        }

        let per_block = (self.block_size() / 4) as u64;
        let pointers = inode.block_pointers();

        if logical < NDIR_BLOCKS as u64 {
            let p = pointers[logical as usize];
            return Ok((p != 0).then_some(Mapping::written(p as u64)));
        }
        let mut remaining = logical - NDIR_BLOCKS as u64;
        for (slot, depth) in [(NDIR_BLOCKS, 1u32), (NDIR_BLOCKS + 1, 2), (NDIR_BLOCKS + 2, 3)] {
            let span = per_block.pow(depth);
            if remaining < span {
                let mut block = pointers[slot] as u64;
                if block == 0 {
                    return Ok(None);
                }
                // Walk down, one index per level.
                for level in (0..depth).rev() {
                    let stride = per_block.pow(level);
                    let index = (remaining / stride) % per_block;
                    let buf = self.read_block(block).await?;
                    block = get_u32(&buf, (index * 4) as usize) as u64;
                    if block == 0 {
                        return Ok(None);
                    }
                }
                return Ok(Some(Mapping::written(block)));
            }
            remaining -= span;
        }
        Ok(None)
    }

    async fn resolve_extent(&self, inode: &Inode, logical: u64) -> Result<Option<Mapping>> {
        let mut node = inode.block.to_vec();
        let mut space = extent::INLINE_LEN;
        // The depth the next node must have: the root says, each child is
        // exactly one below its parent. That bounds the descent to
        // `EXT4_MAX_EXTENT_DEPTH` + 1 reads, so an index pointing back at its
        // own node (or any cycle) is refused rather than followed for ever
        // (#41, finding 2fc889627985).
        let mut want_depth: Option<u16> = None;

        loop {
            let header = ExtentHeader::decode(&node)?;
            match want_depth {
                None if header.depth > extent::MAX_DEPTH => {
                    return Err(Error::corrupt(
                        "extent header",
                        format!(
                            "tree depth {} is past the most there can be ({})",
                            header.depth,
                            extent::MAX_DEPTH
                        ),
                    ));
                }
                Some(want) if header.depth != want => {
                    return Err(Error::corrupt(
                        "extent header",
                        format!("node at depth {}, expected {want}", header.depth),
                    ));
                }
                _ => {}
            }
            // `ext2fs_extent_header_verify`: the entries in use fit `eh_max`,
            // and `eh_max` fits the node.
            let fits = ExtentHeader::max_entries(space, false);
            if header.max > fits || header.entries > header.max {
                return Err(Error::corrupt(
                    "extent header",
                    format!(
                        "{} entries of {} claimed in a node that holds {fits}",
                        header.entries, header.max
                    ),
                ));
            }

            if header.depth == 0 {
                for i in 0..header.entries as usize {
                    let at = extent::HEADER_LEN + i * extent::ENTRY_LEN;
                    let ext = Extent::decode(&node[at..at + extent::ENTRY_LEN]);
                    let len = ext.effective_len() as u64;
                    if logical >= ext.block as u64 && logical < ext.block as u64 + len {
                        return Ok(Some(Mapping {
                            physical: ext.start + (logical - ext.block as u64),
                            unwritten: ext.is_uninit(),
                        }));
                    }
                }
                return Ok(None);
            }

            // Descend into the last index whose first block is at or below the
            // one we want.
            let mut next = None;
            for i in 0..header.entries as usize {
                let at = extent::HEADER_LEN + i * extent::ENTRY_LEN;
                let idx = ExtentIdx::decode(&node[at..at + extent::ENTRY_LEN]);
                if idx.block as u64 <= logical {
                    next = Some(idx.leaf);
                } else {
                    break;
                }
            }
            let Some(child) = next else {
                return Ok(None);
            };
            node = self.read_block(child).await?;
            space = node.len();
            want_depth = Some(header.depth - 1);
        }
    }

    /// Read a directory's entries.
    pub async fn read_dir(&self, inode: &Inode) -> Result<Vec<DirEntry>> {
        if !inode.is_dir() {
            return Err(Error::corrupt("inode", "not a directory"));
        }
        let blocks = self.mapped_blocks_in_size(inode).await?;

        let mut out = Vec::new();
        for logical in 0..blocks {
            // A hole, or an unwritten block (zeroes), holds no entries.
            let Some(Mapping {
                physical,
                unwritten: false,
            }) = self.map_block(inode, logical).await?
            else {
                continue;
            };
            let buf = self.read_block(physical).await?;
            for entry in dirent::parse_block(&buf)? {
                // Holes and the checksum tail are not names.
                if entry.inode != 0 && !entry.is_tail() && !entry.name.is_empty() {
                    out.push(entry);
                }
            }
        }
        Ok(out)
    }

    /// Look a name up in a directory.
    pub async fn lookup(&self, dir: &Inode, name: &[u8]) -> Result<Option<u32>> {
        // An indexed directory answers in a two-block walk instead of a read
        // of the whole thing, which is the difference between filling a
        // directory in linear time and in quadratic time.
        if dir.flags & iflags::INDEX != 0 {
            // `.` and `..` are not in any leaf the hash selects: the htree
            // root (block 0) holds them, ahead of its index (#41, finding
            // 365c10e717d1). Read them from there.
            if name == b"." || name == b".." {
                if let Some(Mapping {
                    physical,
                    unwritten: false,
                }) = self.map_block(dir, 0).await?
                {
                    let root = self.read_block(physical).await?;
                    if let Some(entry) = dirent::parse_block(&root)?
                        .into_iter()
                        .find(|e| e.inode != 0 && e.name == name)
                    {
                        return Ok(Some(entry.inode));
                    }
                }
                // Not where the root keeps them: the slow way below decides.
            } else if let Some(answer) = self.lookup_indexed(dir, name).await? {
                return Ok(answer);
            }
        }
        Ok(self
            .read_dir(dir)
            .await?
            .into_iter()
            .find(|e| e.name == name)
            .map(|e| e.inode))
    }

    /// Look a name up through a directory's hash index.
    ///
    /// The outer `Option` says whether the index could be used at all: `None`
    /// means the directory does not have one that this code understands, and
    /// the caller should read the directory the slow way rather than conclude
    /// the name is absent.
    async fn lookup_indexed(&self, dir: &Inode, name: &[u8]) -> Result<Option<Option<u32>>> {
        let block_size = self.block_size() as usize;
        let Some(root_block) = self.resolve_block(dir, 0).await? else {
            return Ok(None);
        };
        let root = self.read_block(root_block).await?;
        if htree::count_offset(&root, block_size) != Some(htree::ROOT_COUNT_OFFSET) {
            return Ok(None);
        }
        // What this hash walk cannot answer is answered by the linear scan,
        // never by "not found": a casefolded directory (its names are hashed
        // folded), a hash version ext2fs does not know, or a tree deeper
        // than one index level (`largedir`), as `ext2fs_link` refuses them.
        if dir.flags & crate::structs::inode::iflags::CASEFOLD != 0
            || htree::root_hash_version(&root) > htree::version::TEA_UNSIGNED
            || htree::indirect_levels(&root) > 1
        {
            return Ok(None);
        }

        // The root records which hash it was built with; the superblock's
        // flags say which signedness convention that hash used.
        let version = htree::version_for(htree::root_hash_version(&root), self.superblock().flags);
        let (hash, _) = htree::dirhash(version, name, &self.superblock().hash_seed);

        // Descend to the block whose index covers this hash.
        let mut node = root;
        let mut offset = htree::ROOT_COUNT_OFFSET;
        let node_is_interior = htree::indirect_levels(&node) > 0;
        if node_is_interior {
            let chosen = htree::find(&node, offset, hash)?;
            let (_, child) = htree::entry(&node, offset, chosen);
            let Some(physical) = self.resolve_block(dir, child as u64).await? else {
                return Ok(None);
            };
            node = self.read_block(physical).await?;
            match htree::count_offset(&node, block_size) {
                Some(found) => offset = found,
                None => return Ok(None),
            }
        }

        let count = htree::count(&node, offset) as usize;
        let mut at = htree::find(&node, offset, hash)?;

        // Names that share a hash can spill into the following leaves, which
        // say so by setting the low bit of their own hash — the one bit the
        // hash itself never uses. Without following that, a lookup would stop
        // at the first leaf and miss them.
        loop {
            let (_, leaf) = htree::entry(&node, offset, at);
            let Some(physical) = self.resolve_block(dir, leaf as u64).await? else {
                return Ok(None);
            };
            let buf = self.read_block(physical).await?;
            for entry in dirent::parse_block(&buf)? {
                if entry.inode != 0 && entry.name == name {
                    return Ok(Some(Some(entry.inode)));
                }
            }

            at += 1;
            if at >= count {
                // A run of equal hashes can continue into the next interior
                // node's first leaf, which this walk does not reach: let the
                // linear scan decide rather than answer "absent".
                return Ok(if node_is_interior { None } else { Some(None) });
            }
            let (next, _) = htree::entry(&node, offset, at);
            if next & 1 == 0 {
                return Ok(Some(None));
            }
        }
    }

    /// Resolve an absolute path to an inode number.
    pub async fn resolve_path(&self, path: &str) -> Result<Option<u32>> {
        let mut inum = crate::structs::superblock::ino::ROOT;
        for component in path.split('/').filter(|c| !c.is_empty() && *c != ".") {
            let dir = self.read_inode(inum).await?;
            match self.lookup(&dir, component.as_bytes()).await? {
                Some(next) => inum = next,
                None => return Ok(None),
            }
        }
        Ok(Some(inum))
    }

    /// The logical blocks worth reading for a directory: those inside
    /// `i_size`, and no further than the last block the inode maps. A corrupt
    /// `i_size` of 2^60 would otherwise be 2^48 lookups of nothing;
    /// `ext2fs_dir_iterate` walks the map, not the size.
    async fn mapped_blocks_in_size(&self, inode: &Inode) -> Result<u64> {
        let mut last: Option<u64> = None;
        self.walk_blocks(inode, |b| {
            if let Some(l) = b.logical {
                last = Some(last.map_or(l, |m| m.max(l)));
            }
        })
        .await?;
        let in_size = inode.size.div_ceil(self.block_size() as u64);
        Ok(last.map_or(0, |l| (l + 1).min(in_size)))
    }

    /// Read a whole file.
    ///
    /// A size past what memory can hold is an error, not an abort: `i_size`
    /// comes from the disk.
    pub async fn read_file(&self, inode: &Inode) -> Result<Vec<u8>> {
        let block_size = self.block_size() as u64;
        let len = usize::try_from(inode.size)
            .map_err(|_| Error::corrupt("inode", "file larger than memory"))?;
        let mut out = Vec::new();
        out.try_reserve_exact(len)
            .map_err(|_| Error::corrupt("inode", "file larger than memory"))?;
        let blocks = inode.size.div_ceil(block_size);

        for logical in 0..blocks {
            match self.map_block(inode, logical).await? {
                // A hole reads as zeroes, which is what a sparse file means;
                // so does an unwritten extent, whatever its block still holds
                // (#41, finding 24146537d73e).
                None
                | Some(Mapping {
                    unwritten: true, ..
                }) => out.resize(out.len() + block_size as usize, 0),
                Some(Mapping {
                    physical,
                    unwritten: false,
                }) => out.extend_from_slice(&self.read_block(physical).await?),
            }
        }
        out.truncate(inode.size as usize);
        Ok(out)
    }

    /// Recompute a directory block's checksum tail after modifying it.
    pub fn stamp_dir_block(&self, block: &mut [u8], inum: u32, generation: u32) {
        if !self.has_metadata_csum() {
            return;
        }
        let limit = block.len() - dirent::TAIL_LEN;
        let c = csum::dirent_csum(self.csum_seed, inum, generation, &block[..limit]);
        dirent::set_block_csum(block, c);
    }

    /// Stamp a bitmap's checksum into a group descriptor.
    pub fn stamp_bitmap_csum(&self, desc: &mut GroupDesc, bitmap: &[u8], is_block_bitmap: bool) {
        if !self.has_metadata_csum() {
            return;
        }
        let c = csum::bitmap_csum(self.csum_seed, bitmap);
        if is_block_bitmap {
            desc.block_bitmap_csum = c;
        } else {
            desc.inode_bitmap_csum = c;
        }
    }

    /// The bitmap a group's flags say to compute rather than read.
    ///
    /// `BLOCK_UNINIT` and `INODE_UNINIT` say the block on disk was never
    /// written: nothing in the group is in use, and the group descriptor
    /// checksum vouches for it. `mke2fs` skips those writes and so do we, so a
    /// reader that trusted the block would be reading whatever the medium
    /// happened to hold. Everything past the last real bit is padding, which
    /// is set, exactly as a written bitmap has it.
    fn uninit_bitmap(&self, bits_in_use: u32) -> Vec<u8> {
        let block_size = self.superblock.block_size() as usize;
        let mut bitmap = vec![0u8; block_size];
        for bit in bits_in_use as usize..block_size * 8 {
            bitmap[bit / 8] |= 1 << (bit % 8);
        }
        bitmap
    }

    /// Whether group `group`'s descriptor checksum matches its contents
    /// (`ext2fs_group_desc_csum_verify`).
    pub fn group_desc_csum_ok(&self, group: u32) -> bool {
        let Some(desc) = self.group_descs.get(group as usize) else {
            return false;
        };
        if self.csum_scheme == GroupDescCsum::None {
            return true;
        }
        desc.checksum == self.group_desc_csum(group, desc)
    }

    /// Read a group's block bitmap.
    ///
    /// A `BLOCK_UNINIT` group's bitmap is computed, not read, as
    /// `read_bitmaps` and `mark_uninit_bg_group_blocks` compute it: nothing
    /// in use but the group's own superblock and descriptor copies and
    /// whichever of its own bitmaps and inode table lie inside it. The flag
    /// is believed only from a descriptor whose checksum verifies; otherwise
    /// the block on disk is read.
    pub async fn read_block_bitmap(&self, group: u32) -> Result<Vec<u8>> {
        let desc = self.group_descs.get(group as usize).ok_or_else(|| {
            Error::corrupt("group descriptor", format!("no group {group}"))
        })?;
        if desc.block_uninit()
            && self.csum_scheme != GroupDescCsum::None
            && self.group_desc_csum_ok(group)
        {
            let mut bitmap = self.uninit_bitmap(self.superblock.clusters_per_group);
            let first = self.group_first_block(group);
            let end = first + self.superblock.blocks_per_group as u64;
            let bits = self.superblock.cluster_bits();
            let mut mark = |start: u64, len: u64| {
                for b in start.max(first)..(start.saturating_add(len)).min(end) {
                    let bit = (b - first) >> bits;
                    bitmap[(bit / 8) as usize] |= 1 << (bit % 8);
                }
            };
            mark(first, self.super_overhead(group) as u64);
            if desc.inode_table != 0 {
                mark(desc.inode_table, self.superblock.itable_blocks_per_group() as u64);
            }
            for blk in [desc.block_bitmap, desc.inode_bitmap] {
                if blk != 0 {
                    mark(blk, 1);
                }
            }
            return Ok(bitmap);
        }
        self.read_block(desc.block_bitmap).await
    }

    /// Read a group's inode bitmap.
    ///
    /// An `INODE_UNINIT` group's bitmap is computed, not read — see
    /// [`Filesystem::uninit_bitmap`].
    pub async fn read_inode_bitmap(&self, group: u32) -> Result<Vec<u8>> {
        let desc = self.group_descs.get(group as usize).ok_or_else(|| {
            Error::corrupt("group descriptor", format!("no group {group}"))
        })?;
        if desc.inode_uninit()
            && self.csum_scheme != GroupDescCsum::None
            && self.group_desc_csum_ok(group)
        {
            return Ok(self.uninit_bitmap(self.superblock.inodes_per_group));
        }
        self.read_block(desc.inode_bitmap).await
    }

    /// Set or clear a bit in a bitmap buffer.
    pub fn set_bit(bitmap: &mut [u8], index: u64, on: bool) {
        let byte = (index / 8) as usize;
        let mask = 1u8 << (index % 8);
        if on {
            bitmap[byte] |= mask;
        } else {
            bitmap[byte] &= !mask;
        }
    }

    /// Test a bit in a bitmap buffer.
    pub fn test_bit(bitmap: &[u8], index: u64) -> bool {
        bitmap[(index / 8) as usize] & (1u8 << (index % 8)) != 0
    }

    /// Write a `u32` into a buffer, for callers building indirect blocks.
    pub fn put_pointer(buf: &mut [u8], index: usize, block: u32) {
        put_u32(buf, index * 4, block);
    }

    /// Total blocks in a group, which for the last group may be short.
    pub fn group_block_count(&self, group: u32) -> u32 {
        let sb = &self.superblock;
        let first = sb.first_data_block as u64 + group as u64 * sb.blocks_per_group as u64;
        let last = (first + sb.blocks_per_group as u64 - 1).min(sb.blocks_count - 1);
        (last - first + 1) as u32
    }

    /// First block of a group.
    pub fn group_first_block(&self, group: u32) -> u64 {
        self.superblock.first_data_block as u64
            + group as u64 * self.superblock.blocks_per_group as u64
    }

    /// Which group a block belongs to.
    pub fn group_of_block(&self, block: u64) -> u32 {
        ((block - self.superblock.first_data_block as u64)
            / self.superblock.blocks_per_group as u64) as u32
    }

    /// Consume the filesystem, returning the device.
    pub fn into_device(self) -> D {
        self.device
    }
}

/// Number of block pointers in an inode. Re-exported for callers building maps.
pub const INODE_POINTERS: usize = N_BLOCKS;


/// An extent node's depth against what its place in the tree requires: the
/// root at most `EXT4_MAX_EXTENT_DEPTH`, every child one below its parent
/// (`ext2fs_extent_get`'s EXTENT_DOWN refuses to go past the root's depth).
fn check_extent_depth(depth: u16, want: Option<u16>) -> Result<()> {
    match want {
        None if depth > extent::MAX_DEPTH => Err(Error::corrupt(
            "extent tree",
            format!("tree depth {depth} is past the most there can be ({})", extent::MAX_DEPTH),
        )),
        Some(want) if depth != want => Err(Error::corrupt(
            "extent tree",
            format!("node at depth {depth}, expected {want}"),
        )),
        _ => Ok(()),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::MemDevice;
    use crate::format::format;
    use crate::params::{Params, Profile};
    use crate::structs::superblock::ino;

    const MIB: u64 = 1024 * 1024;

    async fn formatted(profile: Profile, size: u64) -> Filesystem<MemDevice> {
        let dev = MemDevice::new(size);
        let params = Params::new(profile)
            .uuid(*b"0123456789abcdef")
            .mkfs_time(1_700_000_000);
        format(&dev, &params).await.unwrap();
        Filesystem::open(dev).await.unwrap()
    }

    #[tokio::test]
    async fn opens_what_the_formatter_wrote() {
        let fs = formatted(Profile::Ext4, 64 * MIB).await;
        assert_eq!(fs.block_size(), 1024);
        assert_eq!(fs.superblock().blocks_count, 65536);
        assert_eq!(fs.group_count(), 8);
        assert_eq!(fs.group_descs().len(), 8);
        assert!(fs.has_metadata_csum());
        assert!(fs.uses_extents());
    }

    #[tokio::test]
    async fn reads_the_root_directory() {
        for profile in [Profile::Ext2, Profile::Ext3, Profile::Ext4] {
            let fs = formatted(profile, 64 * MIB).await;
            let root = fs.read_inode(ino::ROOT).await.unwrap();
            assert!(root.is_dir(), "{}", profile.name());
            assert_eq!(root.links_count, 3, "{}", profile.name());

            let entries = fs.read_dir(&root).await.unwrap();
            let names: Vec<String> = entries.iter().map(|e| e.name_string()).collect();
            assert_eq!(names, vec![".", "..", "lost+found"], "{}", profile.name());
        }
    }

    #[tokio::test]
    async fn resolves_paths() {
        let fs = formatted(Profile::Ext4, 64 * MIB).await;
        assert_eq!(fs.resolve_path("/").await.unwrap(), Some(ino::ROOT));
        assert_eq!(fs.resolve_path("/lost+found").await.unwrap(), Some(11));
        assert_eq!(fs.resolve_path("/nope").await.unwrap(), None);
    }

    #[tokio::test]
    async fn lost_and_found_is_a_directory_with_the_expected_links() {
        let fs = formatted(Profile::Ext4, 64 * MIB).await;
        let lpf_ino = fs.resolve_path("/lost+found").await.unwrap().unwrap();
        let lpf = fs.read_inode(lpf_ino).await.unwrap();
        assert!(lpf.is_dir());
        assert_eq!(lpf.links_count, 2);

        let entries = fs.read_dir(&lpf).await.unwrap();
        let names: Vec<String> = entries.iter().map(|e| e.name_string()).collect();
        assert_eq!(names, vec![".", ".."]);
    }

    #[tokio::test]
    async fn walks_the_blocks_of_an_extent_mapped_inode() {
        let fs = formatted(Profile::Ext4, 64 * MIB).await;
        let lpf_ino = fs.resolve_path("/lost+found").await.unwrap().unwrap();
        let lpf = fs.read_inode(lpf_ino).await.unwrap();

        let mut data = Vec::new();
        fs.walk_blocks(&lpf, |b| {
            if b.kind == BlockKind::Data {
                data.push(b.physical);
            }
        })
        .await
        .unwrap();

        // 16 KiB of lost+found at 1 KiB blocks, capped at the 12 direct blocks.
        assert_eq!(data.len(), 12);
        // Contiguous, as the formatter allocated it.
        for pair in data.windows(2) {
            assert_eq!(pair[0] + 1, pair[1]);
        }
    }

    #[tokio::test]
    async fn walks_the_blocks_of_an_indirect_mapped_inode() {
        // ext3's journal is large enough to need indirect blocks.
        let fs = formatted(Profile::Ext3, 64 * MIB).await;
        let journal = fs.read_inode(ino::JOURNAL).await.unwrap();
        assert!(!journal.uses_extents());

        let mut data = 0u64;
        let mut meta = 0u64;
        fs.walk_blocks(&journal, |b| match b.kind {
            BlockKind::Data => data += 1,
            BlockKind::Metadata => meta += 1,
        })
        .await
        .unwrap();

        assert_eq!(data, 4096, "journal data blocks");
        assert!(meta > 0, "an indirect map must have metadata blocks");
        // i_blocks counts both, in 512-byte sectors.
        assert_eq!(journal.blocks, (data + meta) * 2);
    }

    #[tokio::test]
    async fn resolve_block_agrees_with_the_walk() {
        for profile in [Profile::Ext3, Profile::Ext4] {
            let fs = formatted(profile, 64 * MIB).await;
            let journal = fs.read_inode(ino::JOURNAL).await.unwrap();

            let mut walked = Vec::new();
            fs.walk_blocks(&journal, |b| {
                if b.kind == BlockKind::Data {
                    walked.push((b.logical.unwrap(), b.physical));
                }
            })
            .await
            .unwrap();
            walked.sort_unstable();

            for &(logical, physical) in walked.iter().step_by(97) {
                assert_eq!(
                    fs.resolve_block(&journal, logical).await.unwrap(),
                    Some(physical),
                    "{} logical block {logical}",
                    profile.name()
                );
            }
        }
    }

    #[tokio::test]
    async fn reads_the_journal_superblock_back_through_the_inode() {
        let fs = formatted(Profile::Ext4, 64 * MIB).await;
        let journal = fs.read_inode(ino::JOURNAL).await.unwrap();
        let first = fs.resolve_block(&journal, 0).await.unwrap().unwrap();
        let buf = fs.read_block(first).await.unwrap();
        assert_eq!(
            crate::journal::get_u32_be(&buf, crate::journal::off::H_MAGIC),
            crate::journal::JBD2_MAGIC
        );
    }

    #[tokio::test]
    async fn inode_checksums_verify() {
        let fs = formatted(Profile::Ext4, 64 * MIB).await;
        for inum in [ino::ROOT, ino::JOURNAL, 11] {
            let raw = fs.read_inode_raw(inum).await.unwrap();
            assert!(
                Inode::verify_checksum(
                    &raw,
                    fs.superblock().inode_size as usize,
                    true,
                    fs.csum_seed(),
                    inum
                )
                .unwrap(),
                "inode {inum}"
            );
        }
    }

    #[tokio::test]
    async fn group_descriptor_checksums_verify() {
        let fs = formatted(Profile::Ext4, 64 * MIB).await;
        let desc_size = fs.superblock().desc_size() as usize;
        for (g, desc) in fs.group_descs().iter().enumerate() {
            let mut buf = vec![0u8; desc_size];
            desc.encode_into(&mut buf, desc_size);
            let expect = csum::group_desc_csum(
                fs.csum_scheme(),
                fs.csum_seed(),
                &fs.superblock().uuid,
                g as u32,
                &buf,
            );
            assert_eq!(desc.checksum, expect, "group {g}");
        }
    }

    #[tokio::test]
    async fn a_backup_superblock_opens_the_filesystem() {
        let fs = formatted(Profile::Ext4, 64 * MIB).await;
        let backup_block = fs.group_first_block(1);
        let dev = fs.into_device();

        let fs = Filesystem::open_with_backup(dev, backup_block).await.unwrap();
        assert_eq!(fs.superblock().blocks_count, 65536);
        assert_eq!(fs.superblock().block_group_nr, 1);
    }

    /// #68: a backup open reads the descriptors after that backup, not the
    /// primary table, and does not believe what they say was never used —
    /// classic and meta_bg, where each descriptor block has a second copy.
    #[tokio::test]
    async fn a_backup_open_reads_the_backups_descriptors() {
        for (features, first_meta_bg) in [("^meta_bg", None), ("meta_bg", None), ("meta_bg", Some(1))] {
            let dev = small_groups(features, first_meta_bg, 256 * MIB).await;
            let fs = Filesystem::open(&dev).await.unwrap();
            let want = fs.group_descs().to_vec();
            assert!(want.iter().any(|d| d.block_uninit() && d.itable_unused > 0));
            // Every primary descriptor block zeroed.
            let zero = vec![0u8; 1024];
            for block in 0..fs.superblock().gdt_blocks() {
                let at = fs.superblock().descriptor_block_loc(block);
                fs.write_block(at, &zero).await.unwrap();
            }
            for group in [1, 3] {
                let block = fs.group_first_block(group);
                let mut backup = Filesystem::open_with_backup(&dev, block).await.unwrap();
                assert_eq!(backup.backup_block(), Some(block));
                assert!(backup.backup_descs_verified(), "{features} group {group}");
                for round in ["open", "reload"] {
                    for (g, (got, want)) in backup.group_descs().iter().zip(&want).enumerate() {
                        assert_eq!(
                            (got.block_bitmap, got.inode_bitmap, got.inode_table),
                            (want.block_bitmap, want.inode_bitmap, want.inode_table),
                            "{features} {first_meta_bg:?}: {round} from group {group}: group {g}"
                        );
                        assert!(!got.block_uninit() && !got.inode_uninit());
                        assert_eq!(got.itable_unused, 0);
                        assert_eq!(got.checksum, backup.group_desc_csum(g as u32, got));
                    }
                    backup.reload().await.unwrap();
                }
            }
        }
    }

    /// The whole device, for before-and-after comparisons.
    async fn image(dev: &MemDevice) -> Vec<u8> {
        let mut all = vec![0u8; dev.size() as usize];
        dev.read_at(0, &mut all).await.unwrap();
        all
    }

    /// 1 KiB blocks, so a small device has many groups: 8 MiB per group and,
    /// with 64-byte descriptors, 16 groups per descriptor block.
    async fn small_groups(features: &str, first_meta_bg: Option<u32>, size: u64) -> MemDevice {
        let dev = MemDevice::new(size);
        let mut params = Params::new(Profile::Ext4)
            .block_size(1024)
            .no_journal()
            .features(features)
            .uuid(*b"0123456789abcdef")
            .mkfs_time(1_700_000_000);
        params.first_meta_bg = first_meta_bg;
        format(&dev, &params).await.unwrap();
        dev
    }

    /// #33: a descriptor flush straight after a format rewrites what the
    /// format wrote and touches nothing else, under every layout. Before the
    /// fix, under meta_bg every superblock group took the whole table at
    /// `first + 1`, over its bitmaps and inode table.
    #[tokio::test]
    async fn a_descriptor_flush_after_a_format_changes_nothing() {
        let cases: [(&str, &str, Option<u32>); 3] = [
            ("classic", "^meta_bg", None),
            ("meta_bg", "meta_bg", None),
            ("meta_bg, first_meta_bg 1", "meta_bg", Some(1)),
        ];
        for (name, features, first_meta_bg) in cases {
            let dev = small_groups(features, first_meta_bg, 256 * MIB).await;
            let before = image(&dev).await;
            let fs = Filesystem::open(&dev).await.unwrap();
            assert_eq!(fs.meta_bg(), features == "meta_bg", "{name}");
            assert!(fs.superblock().gdt_blocks() > 1, "{name}: needs several descriptor blocks");
            fs.flush_group_descs().await.unwrap();
            fs.flush_primary_group_descs().await.unwrap();
            let after = image(&dev).await;
            let differ: Vec<usize> = before
                .chunks(1024)
                .zip(after.chunks(1024))
                .enumerate()
                .filter(|(_, (a, b))| a != b)
                .map(|(i, _)| i)
                .take(8)
                .collect();
            assert!(differ.is_empty(), "{name}: the flush changed blocks {differ:?}");
        }
    }

    /// A changed descriptor reaches every copy of its block, and the
    /// filesystem still checks clean after the flush.
    #[tokio::test]
    async fn a_changed_descriptor_reaches_every_copy_under_meta_bg() {
        let dev = small_groups("meta_bg", None, 512 * MIB).await;
        let mut fs = Filesystem::open(&dev).await.unwrap();
        let dpb = fs.desc_per_block();
        let groups = fs.group_count();
        assert!(groups >= 3 * dpb, "three meta block groups at least");

        // An unused flag bit set in one descriptor of meta block group 2,
        // undone again before the filesystem is checked.
        let g = 2 * dpb + 3;
        let real = fs.group_descs()[g as usize];
        fs.group_descs_mut()[g as usize].flags ^= 0x8000;
        fs.flush_group_descs().await.unwrap();

        let base = 2 * dpb;
        for holder in [base, base + 1, base + dpb - 1] {
            let at = fs.group_first_block(holder) + fs.group_has_super(holder) as u64;
            let block = fs.read_block(at).await.unwrap();
            let size = fs.superblock().desc_size() as usize;
            let desc = GroupDesc::decode(&block[3 * size..], size);
            assert_eq!(desc.flags, real.flags ^ 0x8000, "copy in group {holder}");
        }
        let reopened = Filesystem::open(&dev).await.unwrap();
        assert_eq!(reopened.group_descs()[g as usize].flags, real.flags ^ 0x8000);

        fs.group_descs_mut()[g as usize] = real;
        fs.flush_group_descs().await.unwrap();
        drop(fs);
        let report = crate::fsck::check(&dev, &crate::fsck::FsckOptions::check_only().force(true))
            .await
            .unwrap();
        assert!(report.is_clean(), "{:?}", report.problems);
    }
    /// #40 (finding e714fcdaac12, fixed by #33): an fsck repair on a meta_bg
    /// filesystem over several descriptor blocks puts right a descriptor in
    /// each of three meta block groups and changes no other block. Every
    /// block but the superblock copies (which a repair stamps) comes back as
    /// the format wrote it: the restored descriptors in all their copies, and
    /// the bitmaps and inode tables beside them untouched.
    #[tokio::test]
    async fn a_repair_under_meta_bg_restores_every_descriptor_and_nothing_else() {
        let dev = small_groups("meta_bg", None, 512 * MIB).await;
        let before = image(&dev).await;
        let mut fs = Filesystem::open(&dev).await.unwrap();
        let dpb = fs.desc_per_block();
        let groups = fs.group_count();
        assert!(groups >= 3 * dpb, "three meta block groups at least");
        assert!(fs.superblock().gdt_blocks() > 1);

        for g in [1, dpb + 2, 2 * dpb + 3] {
            let desc = &mut fs.group_descs_mut()[g as usize];
            assert!(desc.free_blocks_count > 0, "group {g}");
            desc.free_blocks_count -= 1;
        }
        fs.flush_group_descs().await.unwrap();
        let supers: Vec<usize> = (0..groups)
            .filter(|&g| fs.group_has_super(g))
            .map(|g| fs.group_first_block(g) as usize)
            .collect();
        drop(fs);

        let repaired = crate::fsck::check(&dev, &crate::fsck::FsckOptions::repair().force(true))
            .await
            .unwrap();
        assert!(repaired.repaired_anything(), "{:?}", repaired.problems);
        let checked = crate::fsck::check(&dev, &crate::fsck::FsckOptions::check_only().force(true))
            .await
            .unwrap();
        assert!(checked.is_clean(), "{:?}", checked.problems);

        let after = image(&dev).await;
        let differ: Vec<usize> = before
            .chunks(1024)
            .zip(after.chunks(1024))
            .enumerate()
            .filter(|(i, (a, b))| a != b && !supers.contains(i))
            .map(|(i, _)| i)
            .take(8)
            .collect();
        assert!(differ.is_empty(), "the repair changed blocks {differ:?}");
    }

    // --- #41 -------------------------------------------------------------

    /// A regular file whose `i_block` is the given inline extent root.
    fn extent_file(root: [u8; extent::INLINE_LEN], size: u64) -> Inode {
        let mut inode = Inode::new(256, 32);
        inode.mode = 0o100644;
        inode.flags = iflags::EXTENTS;
        inode.size = size;
        inode.block[..extent::INLINE_LEN].copy_from_slice(&root);
        inode
    }

    /// Finding 24146537d73e: an unwritten extent reads as zeroes, not as
    /// whatever its block still holds, through every logical reader — while
    /// its block stays visible to a writer or a checker as the allocation.
    #[tokio::test]
    async fn an_unwritten_extent_reads_as_zeroes_not_as_its_stale_block() {
        let fs = formatted(Profile::Ext4, 64 * MIB).await;
        let bs = fs.block_size() as usize;
        let written = fs.superblock().blocks_count - 20;
        let stale = written + 1;
        fs.write_block(written, &vec![0xcd; bs]).await.unwrap();
        // A deleted file's data, still on the device.
        fs.write_block(stale, &vec![0xab; bs]).await.unwrap();

        let root = extent::build_inline(&[
            Extent {
                block: 0,
                len: 1,
                start: written,
            },
            Extent {
                block: 1,
                len: (extent::INIT_MAX_LEN + 1) as u16,
                start: stale,
            },
        ])
        .unwrap();
        let file = extent_file(root, 2 * bs as u64);

        let data = fs.read_file(&file).await.unwrap();
        assert_eq!(data.len(), 2 * bs);
        assert!(data[..bs].iter().all(|&b| b == 0xcd), "the written block reads back");
        assert!(data[bs..].iter().all(|&b| b == 0), "the unwritten block leaked its old data");

        assert_eq!(
            fs.map_block(&file, 1).await.unwrap(),
            Some(Mapping {
                physical: stale,
                unwritten: true
            })
        );
        assert_eq!(
            fs.map_block(&file, 0).await.unwrap(),
            Some(Mapping {
                physical: written,
                unwritten: false
            })
        );
        // The allocation is still answered, for whoever writes or checks.
        assert_eq!(fs.resolve_block(&file, 1).await.unwrap(), Some(stale));

        // The synchronous reader has always read it this way; the two agree.
        let ext4 = crate::read::Ext4::open(&SyncOver(fs.device())).unwrap();
        assert_eq!(ext4.read_inode_data(&SyncOver(fs.device()), &file).unwrap(), data);
    }

    /// An unwritten block in a directory holds no entries, rather than
    /// whatever names a stale block would parse to.
    #[tokio::test]
    async fn an_unwritten_directory_block_holds_no_entries() {
        let fs = formatted(Profile::Ext4, 64 * MIB).await;
        let lpf_ino = fs.resolve_path("/lost+found").await.unwrap().unwrap();
        let mut lpf = fs.read_inode(lpf_ino).await.unwrap();
        let first = fs.resolve_block(&lpf, 0).await.unwrap().unwrap();
        let stale = fs.superblock().blocks_count - 20;
        // A stale block that parses as a directory naming inode 12.
        let bs = fs.block_size() as usize;
        let ghost = dirent::build_block(
            &[DirEntry::new(12, b"ghost", dirent::file_type::REG_FILE).unwrap()],
            bs,
            false,
        )
        .unwrap();
        fs.write_block(stale, &ghost).await.unwrap();
        lpf.block[..extent::INLINE_LEN].copy_from_slice(
            &extent::build_inline(&[
                Extent {
                    block: 0,
                    len: 1,
                    start: first,
                },
                Extent {
                    block: 1,
                    len: (extent::INIT_MAX_LEN + 1) as u16,
                    start: stale,
                },
            ])
            .unwrap(),
        );
        lpf.size = 2 * bs as u64;
        let names: Vec<Vec<u8>> = fs
            .read_dir(&lpf)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, vec![b".".to_vec(), b"..".to_vec()]);
        assert_eq!(fs.lookup(&lpf, b"ghost").await.unwrap(), None);
    }

    struct SyncOver<'a>(&'a MemDevice);

    impl crate::read::BlockReader for SyncOver<'_> {
        fn read_at(
            &self,
            offset: u64,
            buf: &mut [u8],
        ) -> core::result::Result<(), crate::read::ReadError> {
            futures::executor::block_on(self.0.read_at(offset, buf))
                .map_err(|_| crate::read::ReadError::default())
        }
    }

    /// Finding 2fc889627985: a header claiming more entries than `i_block`
    /// holds is a corruption error, not an index past the 60-byte buffer.
    #[tokio::test]
    async fn an_extent_root_claiming_too_many_entries_is_refused() {
        let fs = formatted(Profile::Ext4, 16 * MIB).await;
        for (entries, max) in [(5u16, 4u16), (5, 5), (200, 200), (3, 2)] {
            let mut root = [0u8; extent::INLINE_LEN];
            ExtentHeader {
                entries,
                max,
                depth: 0,
                generation: 0,
            }
            .encode_into(&mut root);
            let file = extent_file(root, 1 << 20);
            for logical in [0, 100, 1000] {
                let err = fs.map_block(&file, logical).await.unwrap_err();
                assert!(matches!(err, Error::Corrupt { .. }), "{entries}/{max}: {err:?}");
            }
            assert!(fs.read_file(&file).await.is_err());
        }
    }

    /// An index node pointing at itself, a child at the wrong depth, and a
    /// root deeper than any tree can be are all refused; none loops.
    #[tokio::test]
    async fn a_cyclic_or_misdepthed_extent_tree_is_refused() {
        let fs = formatted(Profile::Ext4, 16 * MIB).await;
        let bs = fs.block_size() as usize;
        let node_block = fs.superblock().blocks_count - 10;

        let index_root = |depth: u16, leaf: u64| {
            let mut root = [0u8; extent::INLINE_LEN];
            ExtentHeader {
                entries: 1,
                max: 4,
                depth,
                generation: 0,
            }
            .encode_into(&mut root);
            ExtentIdx { block: 0, leaf }
                .encode_into(&mut root[extent::HEADER_LEN..][..extent::ENTRY_LEN]);
            root
        };
        let index_node = |depth: u16, leaf: u64| {
            let mut node = vec![0u8; bs];
            ExtentHeader {
                entries: 1,
                max: ExtentHeader::max_entries(bs, false),
                depth,
                generation: 0,
            }
            .encode_into(&mut node);
            ExtentIdx { block: 0, leaf }
                .encode_into(&mut node[extent::HEADER_LEN..][..extent::ENTRY_LEN]);
            node
        };

        // The node points back at itself, claiming the root's depth.
        fs.write_block(node_block, &index_node(1, node_block)).await.unwrap();
        let cyclic = extent_file(index_root(1, node_block), bs as u64);
        assert!(matches!(
            fs.map_block(&cyclic, 0).await.unwrap_err(),
            Error::Corrupt { .. }
        ));
        assert!(fs.read_file(&cyclic).await.is_err());

        // A self-pointing node one level down: depth 2 root → depth 1 node
        // → itself, which would now be read as depth 0 and is not.
        let deeper = extent_file(index_root(2, node_block), bs as u64);
        assert!(matches!(
            fs.map_block(&deeper, 0).await.unwrap_err(),
            Error::Corrupt { .. }
        ));

        // Deeper than EXT4_MAX_EXTENT_DEPTH.
        let too_deep = extent_file(index_root(extent::MAX_DEPTH + 1, node_block), bs as u64);
        assert!(matches!(
            fs.map_block(&too_deep, 0).await.unwrap_err(),
            Error::Corrupt { .. }
        ));

        // The same shape done right — root at 1, a leaf at 0 — still reads.
        let mut leaf = vec![0u8; bs];
        ExtentHeader {
            entries: 1,
            max: ExtentHeader::max_entries(bs, false),
            depth: 0,
            generation: 0,
        }
        .encode_into(&mut leaf);
        Extent {
            block: 0,
            len: 1,
            start: node_block + 1,
        }
        .encode_into(&mut leaf[extent::HEADER_LEN..][..extent::ENTRY_LEN]);
        fs.write_block(node_block, &leaf).await.unwrap();
        let good = extent_file(index_root(1, node_block), bs as u64);
        assert_eq!(fs.resolve_block(&good, 0).await.unwrap(), Some(node_block + 1));
    }

    /// Finding 365c10e717d1: `.` and `..` resolve in an indexed directory,
    /// and so does a path through its `..`.
    #[tokio::test]
    async fn dot_and_dotdot_resolve_in_an_indexed_directory() {
        let fs = formatted(Profile::Ext4, 64 * MIB).await;
        let bs = fs.block_size() as usize;
        let lpf_ino = fs.resolve_path("/lost+found").await.unwrap().unwrap();
        let mut lpf = fs.read_inode(lpf_ino).await.unwrap();
        let csum = fs.has_metadata_csum();

        // Block 0 becomes an htree root whose one leaf is block 1, holding
        // a single name.
        let mut root = htree::build_root(bs, lpf_ino, ino::ROOT, fs.superblock().def_hash_version, 0, true, csum);
        htree::set_count(&mut root, htree::ROOT_COUNT_OFFSET, 1);
        htree::set_entry(&mut root, htree::ROOT_COUNT_OFFSET, 0, 0, 1);
        let mut leaf = dirent::build_block(
            &[DirEntry::new(12, b"file", dirent::file_type::REG_FILE).unwrap()],
            bs,
            csum,
        )
        .unwrap();
        if csum {
            let tail = leaf.len() - dirent::TAIL_LEN;
            dirent::write_tail_header(&mut leaf[tail..]);
            fs.stamp_dir_block(&mut leaf, lpf_ino, lpf.generation);
        }
        let b0 = fs.resolve_block(&lpf, 0).await.unwrap().unwrap();
        let b1 = fs.resolve_block(&lpf, 1).await.unwrap().unwrap();
        fs.write_block(b0, &root).await.unwrap();
        fs.write_block(b1, &leaf).await.unwrap();
        lpf.flags |= iflags::INDEX;
        fs.write_inode(lpf_ino, &lpf).await.unwrap();
        let lpf = fs.read_inode(lpf_ino).await.unwrap();

        // The index itself answers ordinary names.
        assert_eq!(fs.lookup(&lpf, b"file").await.unwrap(), Some(12));
        assert_eq!(fs.lookup(&lpf, b"absent").await.unwrap(), None);
        // And the two names the root holds.
        assert_eq!(fs.lookup(&lpf, b".").await.unwrap(), Some(lpf_ino));
        assert_eq!(fs.lookup(&lpf, b"..").await.unwrap(), Some(ino::ROOT));
        assert_eq!(fs.resolve_path("/lost+found/..").await.unwrap(), Some(ino::ROOT));
        assert_eq!(
            fs.resolve_path("/lost+found/../lost+found/file").await.unwrap(),
            Some(12)
        );
    }

    /// Write `value` over the superblock field at `at`, `width` bytes wide.
    async fn corrupt_superblock(dev: &MemDevice, at: usize, width: usize, value: u64) {
        let mut sb = vec![0u8; SUPERBLOCK_LEN];
        dev.read_at(SUPERBLOCK_OFFSET, &mut sb).await.unwrap();
        sb[at..at + width].copy_from_slice(&value.to_le_bytes()[..width]);
        dev.write_at(SUPERBLOCK_OFFSET, &sb).await.unwrap();
    }

    /// Finding 4af102b848bc: geometry nothing can walk is a corruption error
    /// from every open path and from fsck — never a division by zero, a shift
    /// overflow or a descriptor buffer the size of the claimed table.
    #[tokio::test]
    async fn impossible_superblock_geometry_is_refused_not_panicked_on() {
        use crate::structs::superblock::off;
        let cases: &[(&str, usize, usize, u64)] = &[
            ("block size shift 22", off::S_LOG_BLOCK_SIZE, 4, 22),
            ("block size shift 40", off::S_LOG_BLOCK_SIZE, 4, 40),
            ("block size shift 7", off::S_LOG_BLOCK_SIZE, 4, 7),
            ("inode size 0", off::S_INODE_SIZE, 2, 0),
            ("inode size 100", off::S_INODE_SIZE, 2, 100),
            ("inode size 384", off::S_INODE_SIZE, 2, 384),
            ("inode size past the block", off::S_INODE_SIZE, 2, 2048),
            ("no blocks per group", off::S_BLOCKS_PER_GROUP, 4, 0),
            ("blocks per group past a bitmap", off::S_BLOCKS_PER_GROUP, 4, 8 * 1024 + 8),
            ("no inodes per group", off::S_INODES_PER_GROUP, 4, 0),
            ("inodes per group past a bitmap", off::S_INODES_PER_GROUP, 4, 8 * 1024 + 1),
            ("first data block past the end", off::S_FIRST_DATA_BLOCK, 4, u32::MAX as u64),
            // 2^32 − 1 blocks at 1 KiB, 8 Ki blocks per group: a descriptor
            // table of 16 MiB or more, after block 1, on a 16 MiB device.
            ("descriptor table past the device", off::S_BLOCKS_COUNT, 4, u32::MAX as u64),
        ];
        for &(what, at, width, value) in cases {
            let dev = MemDevice::new(16 * MIB);
            let params = Params::new(Profile::Ext4)
                .block_size(1024)
                .uuid(*b"0123456789abcdef");
            format(&dev, &params).await.unwrap();
            corrupt_superblock(&dev, at, width, value).await;

            let err = Filesystem::open(&dev).await.err().unwrap_or_else(|| panic!("{what}: opened"));
            assert!(matches!(err, Error::Corrupt { .. }), "{what}: {err:?}");
            let err = crate::fsck::check(&dev, &crate::fsck::FsckOptions::preen())
                .await
                .err()
                .unwrap_or_else(|| panic!("{what}: checked"));
            assert!(matches!(err, Error::Corrupt { .. }), "{what}: {err:?}");
            // Any other check goes on from the backup (#86).
            let report = crate::fsck::check(&dev, &crate::fsck::FsckOptions::default())
                .await
                .unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(report.exit_code(), 4, "{what}");
            assert_eq!(report.problems[0].code, "superblock-invalid", "{what}");
            // The synchronous reader shares the check.
            assert!(crate::read::Ext4::open(&SyncOver(&dev)).is_err(), "{what}: sync open");
        }
    }

    /// A backup superblock with impossible geometry is passed over rather
    /// than computed with, and `reload` refuses it like `open` does.
    #[tokio::test]
    async fn backup_open_and_reload_check_the_geometry_too() {
        use crate::structs::superblock::off;
        let dev = MemDevice::new(16 * MIB);
        let params = Params::new(Profile::Ext4)
            .block_size(1024)
            .uuid(*b"0123456789abcdef");
        format(&dev, &params).await.unwrap();
        let mut fs = Filesystem::open(&dev).await.unwrap();
        let backup = fs.superblock().blocks_per_group as u64 + 1;
        assert!(Filesystem::open_with_backup(&dev, backup).await.is_ok());

        let mut sb = vec![0u8; 1024];
        dev.read_at(backup * 1024, &mut sb).await.unwrap();
        sb[off::S_LOG_BLOCK_SIZE..][..4].copy_from_slice(&40u32.to_le_bytes());
        dev.write_at(backup * 1024, &sb).await.unwrap();
        assert!(Filesystem::open_with_backup(&dev, backup).await.is_err());

        corrupt_superblock(&dev, off::S_INODE_SIZE, 2, 0).await;
        assert!(matches!(fs.reload().await.unwrap_err(), Error::Corrupt { .. }));
    }
}
