//! Fast-commit replay: `e2fsck`'s `ext4_fc_replay` (mkfs.ext4.rs#21).
//!
//! With `fast_commit`, the kernel logs small changes (a file created, a range
//! of blocks added, an inode updated) not as whole metadata blocks in a
//! journal transaction but as tagged records in an area after the log, the
//! last `s_num_fc_blks` blocks of the journal inode. They belong to the
//! transaction after the last one committed in the log, and recovery applies
//! them after the log's own replay (`fc_do_one_pass` in `recovery.c`).
//!
//! The format is `fast_commit.h`: each record a `struct ext4_fc_tl` (tag and
//! length, little-endian) and its value. The area starts with `HEAD` (the
//! features, none defined, and the transaction); each fast commit ends with
//! `TAIL`, carrying the transaction and the crc32c of every record since the
//! previous tail. A block's unused end is a `PAD`.
//!
//! Two passes, as `e2fsck` makes them (`e2fsck/journal.c`):
//!
//! 1. **Scan** ([`Scan`], `ext4_fc_replay_scan`): walk the records, counting
//!    them, and note the count at each tail whose transaction and checksum
//!    hold. Records past the last good tail are not replayed.
//! 2. **Replay** ([`Replayer`], `ext4_fc_replay`): apply that many records,
//!    in order:
//!    - `ADD_RANGE` / `DEL_RANGE`: the inode's extent list, held while
//!      records for the same inode follow, punched and filled in
//!      (`ext4_modify_extent_list`) with the block bitmap following, then
//!      written back as a new extent tree (`e2fsck_rewrite_extent_tree`,
//!      built with libext2fs's own insert-and-split, so leaves land where
//!      `e2fsck` puts them);
//!    - `INODE`: the inode as logged, except its block map, and `i_blocks`
//!      recounted (`ext2fs_count_blocks`); the inode bitmap follows its link
//!      count;
//!    - `CREAT` / `LINK`: the name, with any old entry of that name removed
//!      first (`ext2fs_unlink` forced, then `ext2fs_link`, including an
//!      indexed directory's lookup, leaf split and tree growth);
//!    - `UNLINK`: the name removed (`ext2fs_unlink`).
//!
//!    Before the first record the superblock is marked `ERROR_FS |
//!    FC_REPLAY` on disk, since the replay is not atomic; after the last, the
//!    group and superblock counts are recomputed from the bitmaps
//!    (`ext2fs_calculate_summary_stats`), the bitmaps written, the
//!    descriptors' flags and checksums set (`ext2fs_set_gdt_csum`) and the
//!    superblock's state put back.
//!
//! Where `e2fsck` 1.47.3 does something that loses data, this does not, and
//! says so at the spot: a symlink's `CREAT` is linked (`e2fsck` returns from
//! the handler before linking it), and a log that wraps does so where the
//! kernel wrote it, before the fast-commit area ([`crate::recovery`]). Not
//! handled, and
//! reported as a failed replay (after which the full check runs, as after
//! any recovery error): inline-data directories, casefolded names, and
//! allocating a directory block anywhere but past its last extent.

use std::collections::BTreeMap;

use crate::bytes::{get_u16, get_u32, put_u16, put_u32};
use crate::csum;
use crate::device::BlockDevice;
use crate::error::Error;
use crate::features::{IncompatFeatures, RoCompatFeatures};
use crate::fs::{BlockKind, Filesystem};
use crate::structs::extent::{self, Extent, ExtentHeader, ExtentIdx, INIT_MAX_LEN};
use crate::structs::group_desc::bg_flags;
use crate::structs::htree;
use crate::structs::inode::{iflags, mode, off as ioff, Inode};
use crate::structs::superblock::state;

/// Fast-commit tags (`EXT4_FC_TAG_*`).
pub mod tag {
    /// `EXT4_FC_TAG_ADD_RANGE`: `fc_ino`, then an on-disk extent.
    pub const ADD_RANGE: u16 = 0x0001;
    /// `EXT4_FC_TAG_DEL_RANGE`: `fc_ino`, `fc_lblk`, `fc_len`.
    pub const DEL_RANGE: u16 = 0x0002;
    /// `EXT4_FC_TAG_CREAT`: parent, inode, name.
    pub const CREAT: u16 = 0x0003;
    /// `EXT4_FC_TAG_LINK`: parent, inode, name.
    pub const LINK: u16 = 0x0004;
    /// `EXT4_FC_TAG_UNLINK`: parent, inode, name.
    pub const UNLINK: u16 = 0x0005;
    /// `EXT4_FC_TAG_INODE`: `fc_ino`, then the raw inode.
    pub const INODE: u16 = 0x0006;
    /// `EXT4_FC_TAG_PAD`
    pub const PAD: u16 = 0x0007;
    /// `EXT4_FC_TAG_TAIL`: transaction, crc32c.
    pub const TAIL: u16 = 0x0008;
    /// `EXT4_FC_TAG_HEAD`: features, transaction.
    pub const HEAD: u16 = 0x0009;
}

/// `EXT4_FC_SUPPORTED_FEATURES`: none.
const SUPPORTED_FEATURES: u32 = 0;
/// Bytes of `struct ext4_fc_tl`.
const TL_LEN: usize = 4;
/// `JBD2_DEFAULT_FAST_COMMIT_BLOCKS`, what `s_num_fc_blks` 0 means.
pub const DEFAULT_FC_BLOCKS: u32 = 256;
/// `EXT2_DIR_NAME_LEN_CSUM`, the tail entry's `name_len` and file type.
const NAME_LEN_CSUM: u16 = 0xDE00;
/// Bytes of `struct ext2_dir_entry_tail`.
const DIRENT_TAIL_LEN: usize = 12;
/// Bytes of `struct ext2_dx_tail`.
const DX_TAIL_LEN: usize = 8;
/// Offset of `i_block` and of `i_generation`: `INODE` replaces everything
/// but the bytes between.
const I_BLOCK: usize = ioff::I_BLOCK;
const I_GENERATION: usize = ioff::I_GENERATION;

/// What a block of the area told the pass reading it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// `JBD2_FC_REPLAY_CONTINUE`: read the next block.
    Continue,
    /// `JBD2_FC_REPLAY_STOP`: the area ends here.
    Stop,
    /// A negative return: the recovery has failed.
    Fail(String),
}

fn le16(buf: &[u8], at: usize) -> u16 {
    if at + 2 <= buf.len() {
        get_u16(buf, at)
    } else {
        0
    }
}

fn le32(buf: &[u8], at: usize) -> u32 {
    if at + 4 <= buf.len() {
        get_u32(buf, at)
    } else {
        0
    }
}

/// The scan pass's state (`struct e2fsck_fc_replay_state`).
#[derive(Debug, Default, Clone)]
pub struct Scan {
    expected_off: u32,
    cur_tag: u32,
    crc: u32,
    /// Records up to and including the last good tail: what replay applies.
    pub num_tags: u32,
}

impl Scan {
    /// `ext4_fc_replay_scan` for the area's block `off`, in a fast commit of
    /// transaction `expected_tid`.
    pub fn block(&mut self, buf: &[u8], off: u32, expected_tid: u32) -> Step {
        if self.expected_off == 0 {
            *self = Scan::default();
            // An area that does not start with a head holds nothing.
            if le16(buf, 0) != tag::HEAD {
                return Step::Stop;
            }
        }
        if off != self.expected_off {
            return Step::Fail(format!(
                "fast commit block {off} read out of order, expected {}",
                self.expected_off
            ));
        }
        self.expected_off += 1;
        let end = buf.len() - 1;
        let mut cur = 0usize;
        while cur < end {
            let t = le16(buf, cur);
            let len = le16(buf, cur + 2) as usize;
            let val = cur + TL_LEN;
            let record = &buf[cur..(val + len).min(buf.len())];
            match t {
                // ADD_RANGE's extent always decodes (ext2fs_decode_extent
                // only refuses a length other than 12, and it is 12).
                tag::ADD_RANGE
                | tag::DEL_RANGE
                | tag::LINK
                | tag::UNLINK
                | tag::CREAT
                | tag::INODE
                | tag::PAD => {
                    self.cur_tag += 1;
                    self.crc = csum::crc32c(self.crc, record);
                }
                tag::TAIL => {
                    self.cur_tag += 1;
                    let tid = le32(buf, val);
                    let fc_crc = le32(buf, val + 4);
                    // The checksum covers the record up to its own crc field.
                    self.crc = csum::crc32c(self.crc, &buf[cur..(val + 4).min(buf.len())]);
                    let good = tid == expected_tid && fc_crc == self.crc;
                    self.crc = 0;
                    if good {
                        self.num_tags = self.cur_tag;
                    } else if self.num_tags > 0 {
                        return Step::Stop;
                    } else {
                        return Step::Fail(format!(
                            "fast commit tail for transaction {tid} (expected {expected_tid}) \
                             fails its checksum"
                        ));
                    }
                }
                tag::HEAD => {
                    let features = le32(buf, val);
                    if features & !SUPPORTED_FEATURES != 0 {
                        return Step::Fail(format!(
                            "fast commit area uses unsupported features {features:#x}"
                        ));
                    }
                    let tid = le32(buf, val + 4);
                    if tid != expected_tid {
                        return Step::Fail(format!(
                            "fast commit area is for transaction {tid}, expected {expected_tid}"
                        ));
                    }
                    self.cur_tag += 1;
                    self.crc = csum::crc32c(self.crc, record);
                }
                _ => {
                    return if self.num_tags > 0 {
                        Step::Stop
                    } else {
                        Step::Fail(format!("unknown fast commit tag {t:#x}"))
                    };
                }
            }
            cur = val + len;
        }
        Step::Continue
    }
}

/// Why a replay step failed: the device, or the replay itself.
enum Fail {
    Device(Error),
    Replay(String),
}

impl From<Error> for Fail {
    fn from(e: Error) -> Self {
        match e {
            Error::Io { .. } | Error::DeviceRead { .. } | Error::OutOfBounds { .. } => {
                Fail::Device(e)
            }
            other => Fail::Replay(other.to_string()),
        }
    }
}

type R<T> = core::result::Result<T, Fail>;

fn fail<T>(msg: impl Into<String>) -> R<T> {
    Err(Fail::Replay(msg.into()))
}

/// One extent of an inode's list (`struct ext2fs_extent`, `e_len` without the
/// unwritten bit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ex {
    lblk: u64,
    pblk: u64,
    len: u64,
    uninit: bool,
}

impl Ex {
    fn end(&self) -> u64 {
        self.lblk.wrapping_add(self.len).wrapping_sub(1)
    }
    fn pend(&self) -> u64 {
        self.pblk.wrapping_add(self.len).wrapping_sub(1)
    }
    fn decode(raw: &[u8]) -> Self {
        let e = Extent::decode(raw);
        Self {
            lblk: e.block as u64,
            pblk: e.start,
            len: e.effective_len() as u64,
            uninit: e.is_uninit(),
        }
    }
    fn encode(&self) -> [u8; extent::ENTRY_LEN] {
        let mut out = [0u8; extent::ENTRY_LEN];
        let len = if self.uninit { self.len + INIT_MAX_LEN as u64 } else { self.len };
        Extent {
            block: self.lblk as u32,
            len: len as u16,
            start: self.pblk,
        }
        .encode_into(&mut out);
        out
    }
}

/// The extent list held between records (`struct extent_list`).
#[derive(Debug, Default)]
struct ExtentList {
    ino: u32,
    extents: Vec<Ex>,
    blocks_freed: u64,
}

/// A node on the rightmost path of an extent tree being appended to: the
/// root (`pblk` 0, the 60 bytes of `i_block`) or a block.
#[derive(Debug, Clone)]
struct Node {
    pblk: u64,
    buf: Vec<u8>,
}

impl Node {
    fn entries(&self) -> usize {
        get_u16(&self.buf, 2) as usize
    }
    fn set_entries(&mut self, n: usize) {
        put_u16(&mut self.buf, 2, n as u16);
    }
    fn max(&self) -> usize {
        get_u16(&self.buf, 4) as usize
    }
    fn depth(&self) -> u16 {
        get_u16(&self.buf, 6)
    }
    fn slot(&self, i: usize) -> usize {
        extent::HEADER_LEN + i * extent::ENTRY_LEN
    }
}

/// An extent tree's rightmost path, appended to as `ext2fs_extent_insert`
/// with `EXT2_EXTENT_INSERT_AFTER` on the last extent appends to it.
struct Tree {
    path: Vec<Node>,
    /// Blocks the tree gained (`ext2fs_iblk_add_blocks(.., 1)` per split).
    added: u64,
}

/// The tree's block nodes no longer on the rightmost path, to be written.
type Evicted = Vec<Node>;

/// `ext2fs_extent_header_verify` for a node of `size` bytes.
fn header_ok(buf: &[u8], size: usize) -> bool {
    let Ok(h) = ExtentHeader::decode(buf) else {
        return false;
    };
    let max = (size - extent::HEADER_LEN) / extent::ENTRY_LEN;
    let max_entries = h.max as usize;
    h.entries <= h.max && max_entries <= max && max_entries + 2 >= max
}

/// The replay pass (`ext4_fc_replay` and what it calls).
pub struct Replayer<'a, D: BlockDevice> {
    fs: &'a mut Filesystem<D>,
    num_tags: u32,
    started: bool,
    finished: bool,
    saved_state: u16,
    bits: u32,
    block_maps: BTreeMap<u32, Vec<u8>>,
    inode_maps: BTreeMap<u32, Vec<u8>>,
    /// Blocks BLOCK_UNINIT groups' metadata occupies, by the group they are
    /// in: `mark_uninit_bg_group_blocks`, applied as each bitmap is loaded.
    uninit_marks: BTreeMap<u32, Vec<(u64, u64)>>,
    list: ExtentList,
    /// Records applied.
    pub tags: u32,
}

impl<'a, D: BlockDevice> Replayer<'a, D> {
    /// A replay of the `num_tags` records the scan found good.
    pub fn new(fs: &'a mut Filesystem<D>, num_tags: u32) -> Self {
        let bits = fs.superblock().cluster_bits();
        Self {
            fs,
            num_tags,
            started: false,
            finished: false,
            saved_state: 0,
            bits,
            block_maps: BTreeMap::new(),
            inode_maps: BTreeMap::new(),
            uninit_marks: BTreeMap::new(),
            list: ExtentList::default(),
            tags: 0,
        }
    }

    /// The replay pass for one block of the area. Device errors are errors;
    /// a replay that cannot go on is [`Step::Fail`].
    pub async fn block(&mut self, buf: &[u8]) -> crate::error::Result<Step> {
        match self.block_inner(buf).await {
            Ok(step) => Ok(step),
            Err(Fail::Device(e)) => Err(e),
            Err(Fail::Replay(msg)) => Ok(Step::Fail(msg)),
        }
    }

    async fn block_inner(&mut self, buf: &[u8]) -> R<Step> {
        if self.num_tags == 0 {
            return self.done().await;
        }
        if !self.started {
            self.start().await?;
        }
        let end = buf.len() - 1;
        let mut cur = 0usize;
        while cur < end {
            let t = le16(buf, cur);
            let len = le16(buf, cur + 2) as usize;
            let val = cur + TL_LEN;
            if self.num_tags == 0 {
                return self.done().await;
            }
            self.num_tags -= 1;
            self.tags += 1;
            match t {
                tag::CREAT | tag::LINK => self.link_and_create(buf, val, len).await?,
                tag::UNLINK => self.unlink_tag(buf, val, len).await?,
                tag::ADD_RANGE => self.add_range(buf, val).await?,
                tag::DEL_RANGE => self.del_range(buf, val).await?,
                tag::INODE => self.inode_tag(buf, val).await?,
                tag::TAIL => self.flush_extents(0).await?,
                tag::PAD | tag::HEAD => {}
                _ => return fail(format!("unknown fast commit tag {t:#x} in replay")),
            }
            cur = val + len;
        }
        Ok(Step::Continue)
    }

    /// The first record: bitmaps in, and the filesystem marked as being
    /// replayed into, on disk, before anything else is written.
    async fn start(&mut self) -> R<()> {
        self.started = true;
        self.collect_uninit_marks();
        let sb = self.fs.superblock_mut();
        self.saved_state = sb.state;
        sb.state |= state::ERROR_FS | state::FC_REPLAY;
        self.fs.flush_superblock().await?;
        self.fs.flush_primary_group_descs().await?;
        Ok(())
    }

    /// `replay_done`.
    async fn done(&mut self) -> R<Step> {
        if !self.started || self.finished {
            return Ok(Step::Stop);
        }
        self.finished = true;
        self.finish().await?;
        Ok(Step::Stop)
    }

    // ---------------------------------------------------------------- bitmaps

    fn csum_flag(&self) -> bool {
        let ro = self.fs.superblock().feature_ro_compat;
        ro.contains(RoCompatFeatures::GDT_CSUM) || ro.contains(RoCompatFeatures::METADATA_CSUM)
    }

    fn ratio(&self) -> u64 {
        1u64 << self.bits
    }

    fn mask(&self) -> u64 {
        self.ratio() - 1
    }

    fn inode_blocks_per_group(&self) -> u64 {
        let sb = self.fs.superblock();
        (sb.inodes_per_group as u64 * sb.inode_size as u64).div_ceil(sb.block_size() as u64)
    }

    /// `mark_uninit_bg_group_blocks`: what each BLOCK_UNINIT group's bitmap
    /// would hold, wherever it lies.
    fn collect_uninit_marks(&mut self) {
        let groups = self.fs.group_count();
        let blocks_count = self.fs.superblock().blocks_count;
        let itb = self.inode_blocks_per_group();
        let mut marks: Vec<(u64, u64)> = Vec::new();
        for g in 0..groups {
            let d = self.fs.group_descs()[g as usize];
            if d.flags & bg_flags::BLOCK_UNINIT == 0 {
                continue;
            }
            marks.extend(self.super_and_bgd(g));
            if d.inode_table != 0 {
                marks.push((d.inode_table, itb));
            }
            for b in [d.block_bitmap, d.inode_bitmap] {
                if b != 0 && b < blocks_count {
                    marks.push((b, 1));
                }
            }
        }
        for (start, len) in marks {
            if let Some(g) = self.group_of(start) {
                self.uninit_marks.entry(g).or_default().push((start, len));
            }
        }
    }

    /// `ext2fs_reserve_super_and_bgd`'s blocks for `group`.
    fn super_and_bgd(&self, group: u32) -> Vec<(u64, u64)> {
        let sb = self.fs.superblock();
        let mut out = Vec::new();
        let has_super = self.fs.group_has_super(group);
        let first = self.fs.group_first_block(group);
        let dpb = self.fs.desc_per_block();
        let meta_bg = self.fs.meta_bg();
        let meta_group = group / dpb;
        if has_super || group == 0 {
            out.push((if has_super { first } else { 0 }, 1));
        }
        let classic = !meta_bg || meta_group < sb.first_meta_bg;
        if has_super && classic {
            let old = first + 1;
            let mut n = if meta_bg {
                sb.first_meta_bg as u64
            } else {
                sb.gdt_blocks() as u64 + sb.reserved_gdt_blocks as u64
            };
            if old + n >= sb.blocks_count {
                n = sb.blocks_count - old;
            }
            out.push((old, n));
        }
        if meta_bg && !classic {
            let within = group % dpb;
            if within == 0 || within == 1 || within == dpb - 1 {
                out.push((first + has_super as u64, 1));
            }
        }
        out
    }

    fn group_of(&self, block: u64) -> Option<u32> {
        let sb = self.fs.superblock();
        if !(sb.first_data_block as u64..sb.blocks_count).contains(&block) {
            return None;
        }
        Some(((block - sb.first_data_block as u64) / sb.blocks_per_group as u64) as u32)
    }

    /// Cluster bit of `block` within its group.
    fn bit_of(&self, block: u64) -> u64 {
        let sb = self.fs.superblock();
        ((block - sb.first_data_block as u64) >> self.bits) % sb.clusters_per_group as u64
    }

    async fn read_block_bitmap(&self, g: u32) -> R<Vec<u8>> {
        let d = self.fs.group_descs()[g as usize];
        let bs = self.fs.block_size() as usize;
        let mut map = if (self.csum_flag() && d.flags & bg_flags::BLOCK_UNINIT != 0)
            || d.block_bitmap == 0
            || d.block_bitmap >= self.fs.superblock().blocks_count
        {
            vec![0u8; bs]
        } else {
            self.fs.read_block(d.block_bitmap).await?
        };
        if let Some(marks) = self.uninit_marks.get(&g) {
            for &(start, len) in marks {
                for b in start..start + len {
                    if self.group_of(b) == Some(g) {
                        let bit = self.bit_of(b);
                        Filesystem::<D>::set_bit(&mut map, bit, true);
                    }
                }
            }
        }
        Ok(map)
    }

    async fn read_inode_bitmap(&self, g: u32) -> R<Vec<u8>> {
        let d = self.fs.group_descs()[g as usize];
        let bs = self.fs.block_size() as usize;
        if (self.csum_flag() && d.flags & bg_flags::INODE_UNINIT != 0)
            || d.inode_bitmap == 0
            || d.inode_bitmap >= self.fs.superblock().blocks_count
        {
            return Ok(vec![0u8; bs]);
        }
        Ok(self.fs.read_block(d.inode_bitmap).await?)
    }

    async fn block_map(&mut self, g: u32) -> R<&mut Vec<u8>> {
        if !self.block_maps.contains_key(&g) {
            let map = self.read_block_bitmap(g).await?;
            self.block_maps.insert(g, map);
        }
        Ok(self.block_maps.get_mut(&g).unwrap())
    }

    async fn inode_map(&mut self, g: u32) -> R<&mut Vec<u8>> {
        if !self.inode_maps.contains_key(&g) {
            let map = self.read_inode_bitmap(g).await?;
            self.inode_maps.insert(g, map);
        }
        Ok(self.inode_maps.get_mut(&g).unwrap())
    }

    /// `ext2fs_{,un}mark_block_bitmap_range2`: every cluster the range
    /// touches; a range outside the filesystem changes nothing.
    async fn mark_range(&mut self, start: u64, len: u64, on: bool) -> R<()> {
        if len == 0 {
            return Ok(());
        }
        let sb = self.fs.superblock();
        let (fdb, count) = (sb.first_data_block as u64, sb.blocks_count);
        let Some(last) = start.checked_add(len - 1) else {
            return Ok(());
        };
        if start < fdb || last >= count {
            return Ok(());
        }
        let first_c = (start - fdb) >> self.bits;
        let last_c = (last - fdb) >> self.bits;
        let cpg = sb.clusters_per_group as u64;
        for c in first_c..=last_c {
            let g = (c / cpg) as u32;
            let map = self.block_map(g).await?;
            Filesystem::<D>::set_bit(map, c % cpg, on);
        }
        Ok(())
    }

    async fn cluster_free(&mut self, block: u64) -> R<bool> {
        let Some(g) = self.group_of(block) else {
            return Ok(false);
        };
        let bit = self.bit_of(block);
        let map = self.block_map(g).await?;
        Ok(!Filesystem::<D>::test_bit(map, bit))
    }

    /// The first free cluster's first block in `from..=to`.
    async fn first_free(&mut self, from: u64, to: u64) -> R<Option<u64>> {
        let ratio = self.ratio();
        let mut b = from & !self.mask();
        while b <= to {
            if self.cluster_free(b).await? {
                return Ok(Some(b.max(from)));
            }
            b += ratio;
        }
        Ok(None)
    }

    /// `ext2fs_new_block3` with no map: the first free cluster at or after
    /// `goal`, then from the start.
    async fn new_block(&mut self, goal: u64) -> R<u64> {
        let sb = self.fs.superblock();
        let (fdb, count) = (sb.first_data_block as u64, sb.blocks_count);
        let mut goal = if goal == 0 || goal >= count { fdb } else { goal };
        goal &= !self.mask();
        if let Some(b) = self.first_free(goal, count - 1).await? {
            return Ok(b);
        }
        if goal > fdb {
            if let Some(b) = self.first_free(fdb, goal - 1).await? {
                return Ok(b);
            }
        }
        fail("no free blocks left for fast commit replay")
    }

    /// `ext2fs_alloc_block2`: allocate, zero and mark one block.
    async fn alloc_block(&mut self, goal: u64) -> R<u64> {
        let block = self.new_block(goal).await?;
        let bs = self.fs.block_size() as usize;
        self.fs.write_block(block, &vec![0u8; bs]).await?;
        self.mark_range(block, 1, true).await?;
        Ok(block)
    }

    /// `ext2fs_find_inode_goal` for an inode with no usable map: the first
    /// block of its flex group.
    fn inode_goal(&self, ino: u32) -> u64 {
        let sb = self.fs.superblock();
        let mut group = (ino - 1) / sb.inodes_per_group;
        if sb.log_groups_per_flex > 0 {
            group &= !((1u32 << sb.log_groups_per_flex) - 1);
        }
        self.fs.group_first_block(group)
    }

    // ----------------------------------------------------------------- inodes

    async fn read_inode(&self, ino: u32) -> R<Vec<u8>> {
        if ino == 0 || ino > self.fs.superblock().inodes_count {
            return fail(format!("fast commit names inode {ino}, outside the filesystem"));
        }
        Ok(self.fs.read_inode_raw(ino).await?)
    }

    /// Write a raw inode, its checksum stamped (`ext2fs_write_inode_full`).
    async fn write_inode(&self, ino: u32, raw: &mut [u8]) -> R<()> {
        let isz = self.fs.superblock().inode_size as usize;
        if self.fs.has_metadata_csum() {
            let has_hi = isz > 128 && get_u16(raw, ioff::I_EXTRA_ISIZE) >= csum::INODE_CSUM_HI_EXTRA_END;
            put_u16(raw, ioff::L_I_CHECKSUM_LO, 0);
            if has_hi {
                put_u16(raw, ioff::I_CHECKSUM_HI, 0);
            }
            let crc = csum::inode_csum(self.fs.csum_seed(), ino, get_u32(raw, I_GENERATION), &raw[..isz]);
            put_u16(raw, ioff::L_I_CHECKSUM_LO, crc as u16);
            if has_hi {
                put_u16(raw, ioff::I_CHECKSUM_HI, (crc >> 16) as u16);
            }
        }
        let (_, block, offset) = self.fs.inode_location(ino)?;
        let mut table = self.fs.read_block(block).await?;
        table[offset..offset + isz].copy_from_slice(&raw[..isz]);
        self.fs.write_block(block, &table).await?;
        Ok(())
    }

    fn huge_file(&self) -> bool {
        self.fs.superblock().feature_ro_compat.contains(RoCompatFeatures::HUGE_FILE)
    }

    fn i_blocks(&self, raw: &[u8]) -> u64 {
        let mut b = get_u32(raw, ioff::I_BLOCKS) as u64;
        if self.huge_file() {
            b |= (get_u16(raw, ioff::L_I_BLOCKS_HI) as u64) << 32;
        }
        b
    }

    fn set_i_blocks(&self, raw: &mut [u8], b: u64) -> R<()> {
        put_u32(raw, ioff::I_BLOCKS, b as u32);
        if self.huge_file() {
            put_u16(raw, ioff::L_I_BLOCKS_HI, (b >> 32) as u16);
        } else if b >> 32 != 0 {
            return fail("i_blocks overflows 32 bits without huge_file");
        }
        Ok(())
    }

    /// `num` blocks in `i_blocks` units (`ext2fs_iblk_*_blocks`).
    fn iblk_units(&self, raw: &[u8], num: u64) -> u64 {
        let flags = get_u32(raw, ioff::I_FLAGS);
        let mut n = num;
        if !self.huge_file() || flags & iflags::HUGE_FILE == 0 {
            n *= self.fs.block_size() as u64 / 512;
        }
        n * self.ratio()
    }

    fn i_size(raw: &[u8]) -> u64 {
        get_u32(raw, ioff::I_SIZE) as u64 | (get_u32(raw, ioff::I_SIZE_HIGH) as u64) << 32
    }

    // ---------------------------------------------------------------- extents

    /// `ext2fs_extent_open2`'s view of an inode's map: `None` when it has
    /// none (`EXT2_ET_INODE_NOT_EXTENT`, or a bad root). An all-zero
    /// `i_block` is an empty tree, and the inode gains `EXTENTS_FL`.
    fn open_tree(raw: &mut [u8]) -> Option<()> {
        let blk = &mut raw[I_BLOCK..I_BLOCK + extent::INLINE_LEN];
        if blk.iter().all(|&b| b == 0) {
            ExtentHeader {
                entries: 0,
                max: ExtentHeader::max_entries(extent::INLINE_LEN, false),
                depth: 0,
                generation: 0,
            }
            .encode_into(blk);
            let flags = get_u32(raw, ioff::I_FLAGS) | iflags::EXTENTS;
            put_u32(raw, ioff::I_FLAGS, flags);
        }
        if get_u32(raw, ioff::I_FLAGS) & iflags::EXTENTS == 0 {
            return None;
        }
        header_ok(&raw[I_BLOCK..I_BLOCK + extent::INLINE_LEN], extent::INLINE_LEN).then_some(())
    }

    async fn read_node(&self, pblk: u64, depth: u16) -> R<Vec<u8>> {
        if pblk >= self.fs.superblock().blocks_count {
            return fail(format!("extent node {pblk} is past the end of the filesystem"));
        }
        let buf = self.fs.read_block(pblk).await?;
        if !header_ok(&buf, buf.len()) || ExtentHeader::decode(&buf).map(|h| h.depth).ok() != Some(depth) {
            return fail(format!("extent node {pblk} has a bad header"));
        }
        Ok(buf)
    }

    /// `e2fsck_read_extents` / `load_extents`: the leaf extents in order,
    /// merged where contiguous, and every index node freed.
    async fn read_extents(&mut self, ino: u32) -> R<()> {
        if self.list.ino == ino {
            return Ok(());
        }
        self.list = ExtentList {
            ino,
            ..Default::default()
        };
        let mut raw = self.read_inode(ino).await?;
        if Self::open_tree(&mut raw).is_none() {
            return fail(format!("inode {ino} has no extent tree to replay into"));
        }
        let root = raw[I_BLOCK..I_BLOCK + extent::INLINE_LEN].to_vec();
        let mut stack: Vec<(Vec<u8>, usize)> = vec![(root, 0)];
        let mut extents: Vec<Ex> = Vec::new();
        let mut freed = Vec::new();
        while let Some((node, i)) = stack.pop() {
            let h = ExtentHeader::decode(&node).map_err(Fail::from)?;
            if i >= h.entries as usize {
                continue;
            }
            let at = extent::HEADER_LEN + i * extent::ENTRY_LEN;
            let entry = node[at..at + extent::ENTRY_LEN].to_vec();
            stack.push((node, i + 1));
            if h.depth > 0 {
                let child = ExtentIdx::decode(&entry).leaf;
                freed.push(child);
                let buf = self.read_node(child, h.depth - 1).await?;
                stack.push((buf, 0));
                continue;
            }
            let ex = Ex::decode(&entry);
            if let Some(last) = extents.last_mut() {
                if last.pblk + last.len == ex.pblk
                    && last.lblk + last.len == ex.lblk
                    && last.uninit == ex.uninit
                    && last.len + ex.len < (1u64 << 32)
                {
                    last.len += ex.len;
                    continue;
                }
            }
            extents.push(ex);
        }
        for b in freed {
            self.mark_range(b, 1, false).await?;
            self.list.blocks_freed += 1;
        }
        self.list.extents = extents;
        Ok(())
    }

    /// `ext4_modify_extent_list`: punch `add`'s range out of the list, then
    /// (unless deleting) put `add` in, sorted and merged; the bitmap loses
    /// every extent the range touched and gains every extent left.
    async fn modify(&mut self, add: Ex, del: bool) -> R<()> {
        let mut list = core::mem::take(&mut self.list.extents);
        let mut i = 0;
        while i < list.len() {
            let cur = list[i];
            if cur.end() < add.lblk {
                i += 1;
                continue;
            }
            if cur.lblk > add.end() {
                break;
            }
            self.mark_range(cur.pblk, cur.len, false).await?;
            if cur.lblk < add.lblk && cur.end() > add.end() {
                let offset = add.end() + 1 - cur.lblk;
                let mut right = cur;
                right.lblk += offset;
                right.pblk += offset;
                right.len -= offset;
                list.insert(i + 1, right);
                list[i].len = add.lblk - cur.lblk;
                break;
            }
            if add.lblk <= cur.lblk && cur.end() <= add.end() {
                list[i].len = 0;
                i += 1;
                continue;
            }
            if cur.end() > add.end() {
                let offset = add.end() + 1 - cur.lblk;
                list[i].lblk += offset;
                list[i].pblk += offset;
                list[i].len -= offset;
                break;
            }
            list[i].len = add.lblk.saturating_sub(cur.lblk);
            i += 1;
        }
        if add.len > 0 && !del {
            list.push(add);
        }
        // ex_sort_and_merge
        list.retain(|e| e.len != 0);
        list.sort_by(|a, b| a.lblk.cmp(&b.lblk).then(a.len.cmp(&b.len)));
        let mut merged: Vec<Ex> = Vec::with_capacity(list.len());
        for e in list {
            if let Some(last) = merged.last_mut() {
                if last.end() + 1 == e.lblk && last.pend() + 1 == e.pblk && last.uninit == e.uninit {
                    last.len += e.len;
                    continue;
                }
            }
            merged.push(e);
        }
        for e in &merged {
            self.mark_range(e.pblk, e.len, true).await?;
        }
        self.list.extents = merged;
        Ok(())
    }

    /// `ext4_fc_flush_extents`: write the held list back unless the next
    /// record is for the same inode. Its errors are not the replay's
    /// (`e2fsck_rewrite_extent_tree`'s result is dropped there too).
    async fn flush_extents(&mut self, next: u32) -> R<()> {
        if self.list.ino == next || self.list.ino == 0 {
            return Ok(());
        }
        let list = core::mem::take(&mut self.list);
        match self.rewrite(&list).await {
            Err(Fail::Device(e)) => Err(Fail::Device(e)),
            _ => Ok(()),
        }
    }

    /// `e2fsck_rewrite_extent_tree`.
    async fn rewrite(&mut self, list: &ExtentList) -> R<()> {
        let ino = list.ino;
        let mut raw = self.read_inode(ino).await?;
        let flags = get_u32(&raw, ioff::I_FLAGS);
        if flags & iflags::INLINE_DATA != 0 {
            return Ok(());
        }
        put_u32(&mut raw, ioff::I_FLAGS, flags & !iflags::EXTENTS);
        raw[I_BLOCK..I_BLOCK + extent::INLINE_LEN].fill(0);
        let freed = self.iblk_units(&raw, list.blocks_freed);
        let have = self.i_blocks(&raw);
        if freed > have {
            return fail("fewer blocks than were freed");
        }
        self.set_i_blocks(&mut raw, have - freed)?;
        Self::open_tree(&mut raw);
        let mut tree = Tree {
            path: vec![Node {
                pblk: 0,
                buf: raw[I_BLOCK..I_BLOCK + extent::INLINE_LEN].to_vec(),
            }],
            added: 0,
        };
        let generation = get_u32(&raw, I_GENERATION);
        let mut evicted = Vec::new();
        let mut result = Ok(());
        'all: for e in &list.extents {
            let max = if e.uninit { INIT_MAX_LEN as u64 - 1 } else { INIT_MAX_LEN as u64 };
            let mut piece = *e;
            while piece.len > 0 {
                let mut chunk = piece;
                chunk.len = piece.len.min(max);
                if let Err(err) = self.append(&mut tree, &mut evicted, ino, &chunk.encode()).await {
                    result = Err(err);
                    break 'all;
                }
                piece.lblk += chunk.len;
                piece.pblk += chunk.len;
                piece.len -= chunk.len;
            }
        }
        self.write_nodes(ino, generation, &tree, &evicted).await?;
        raw[I_BLOCK..I_BLOCK + extent::INLINE_LEN].copy_from_slice(&tree.path[0].buf);
        if let Err(err) = result {
            // The library has written the root as far as it got (each
            // update at level 0 writes the inode), splits counted.
            let b = self.i_blocks(&raw) + self.iblk_units(&raw, tree.added);
            let _ = self.set_i_blocks(&mut raw, b);
            self.write_inode(ino, &mut raw).await?;
            return Err(err);
        }
        let count = self.count_blocks(&mut raw).await?;
        let units = self.iblk_units(&raw, count);
        self.set_i_blocks(&mut raw, units)?;
        self.write_inode(ino, &mut raw).await
    }

    /// Append one extent (already encoded) after the last, splitting as
    /// `extent_node_split` splits at the end of a file.
    async fn append(&mut self, tree: &mut Tree, evicted: &mut Evicted, ino: u32, entry: &[u8]) -> R<()> {
        let leaf = tree.path.len() - 1;
        if tree.path[leaf].entries() >= tree.path[leaf].max() {
            self.split(tree, evicted, ino).await?;
        }
        let leaf = tree.path.last_mut().unwrap();
        let n = leaf.entries();
        let at = leaf.slot(n);
        leaf.buf[at..at + extent::ENTRY_LEN].copy_from_slice(entry);
        leaf.set_entries(n + 1);
        Ok(())
    }

    /// `extent_node_split` of the leaf, which first splits every full node
    /// above it, outermost first (its recursion on a full parent). On the
    /// rightmost path, so `no_balance`: one entry moves, except at the root,
    /// which moves them all.
    async fn split(&mut self, tree: &mut Tree, evicted: &mut Evicted, ino: u32) -> R<()> {
        let leaf = tree.path.len() - 1;
        let mut top = leaf;
        while top > 0 && tree.path[top - 1].entries() >= tree.path[top - 1].max() {
            top -= 1;
        }
        for height in (0..=leaf - top).rev() {
            self.split_one(tree, evicted, ino, height).await?;
        }
        Ok(())
    }

    /// Split the node `height` levels above the leaf, its parent having room.
    async fn split_one(&mut self, tree: &mut Tree, evicted: &mut Evicted, ino: u32, height: usize) -> R<()> {
        let level = tree.path.len() - 1 - height;
        let node = &tree.path[level];
        let first = if node.depth() == 0 {
            Extent::decode(&node.buf[node.slot(0)..]).start
        } else {
            ExtentIdx::decode(&node.buf[node.slot(0)..]).leaf
        };
        let mut goal = first.wrapping_sub(self.ratio()) & !self.mask();
        let tocopy = if level == 0 { node.entries() } else { 1 };
        if tocopy == 0 {
            return fail("cannot split an empty extent node");
        }
        if goal == 0 {
            goal = self.inode_goal(ino);
        }
        let new_pblk = self.alloc_block(goal).await?;
        let bs = self.fs.block_size() as usize;
        let node = &tree.path[level];
        let mut buf = vec![0u8; bs];
        buf[..extent::HEADER_LEN].copy_from_slice(&node.buf[..extent::HEADER_LEN]);
        put_u16(&mut buf, 2, tocopy as u16);
        put_u16(&mut buf, 4, ((bs - extent::HEADER_LEN) / extent::ENTRY_LEN) as u16);
        let from = node.slot(node.entries() - tocopy);
        let bytes = tocopy * extent::ENTRY_LEN;
        buf[extent::HEADER_LEN..extent::HEADER_LEN + bytes].copy_from_slice(&node.buf[from..from + bytes]);
        let new_start = get_u32(&buf, extent::HEADER_LEN);
        let mut idx = [0u8; extent::ENTRY_LEN];
        ExtentIdx {
            block: new_start,
            leaf: new_pblk,
        }
        .encode_into(&mut idx);
        let new_node = Node { pblk: new_pblk, buf };
        if level == 0 {
            let root = &mut tree.path[0];
            let depth = root.depth() + 1;
            root.set_entries(1);
            put_u16(&mut root.buf, 6, depth);
            let at = root.slot(0);
            root.buf[at..at + extent::ENTRY_LEN].copy_from_slice(&idx);
            tree.path.insert(1, new_node);
        } else {
            let n = tree.path[level].entries();
            tree.path[level].set_entries(n - tocopy);
            let old = core::mem::replace(&mut tree.path[level], new_node);
            evicted.push(old);
            let parent = &mut tree.path[level - 1];
            let n = parent.entries();
            let at = parent.slot(n);
            parent.buf[at..at + extent::ENTRY_LEN].copy_from_slice(&idx);
            parent.set_entries(n + 1);
        }
        tree.added += 1;
        Ok(())
    }

    /// Write a tree's block nodes, each with its checksum tail.
    async fn write_nodes(&self, ino: u32, generation: u32, tree: &Tree, evicted: &Evicted) -> R<()> {
        for node in evicted.iter().chain(tree.path.iter().skip(1)) {
            let mut buf = node.buf.clone();
            if self.fs.has_metadata_csum() {
                let tail = extent::tail_offset(node.max() as u16);
                if tail + 4 <= buf.len() {
                    let c = csum::extent_block_csum(self.fs.csum_seed(), ino, generation, &buf[..tail]);
                    put_u32(&mut buf, tail, c);
                }
            }
            self.fs.write_block(node.pblk, &buf).await?;
        }
        Ok(())
    }

    /// `ext2fs_count_blocks`, as 1.47.3 counts: the leaves' blocks, plus one
    /// for each index node above a leaf whose end differs from the last one
    /// counted at its level. (A tree of several leaves under the root counts
    /// one block for them all; `e2fsck`'s pass 1 then corrects `i_blocks`.)
    async fn count_blocks(&self, raw: &mut [u8]) -> R<u64> {
        if Self::open_tree(raw).is_none() {
            return Ok(0);
        }
        let bs = self.fs.block_size() as u64;
        let root = raw[I_BLOCK..I_BLOCK + extent::INLINE_LEN].to_vec();
        let root_end = Self::i_size(raw).div_ceil(bs);
        let depth = get_u16(&root, 6) as usize;
        let mut ends = vec![0u64; depth + 1];
        let mut counted: Vec<Option<u64>> = vec![None; depth];
        let mut total = 0u64;
        // (node, next entry, level, end)
        let mut stack: Vec<(Vec<u8>, usize, usize, u64)> = vec![(root, 0, 0, root_end)];
        while let Some((node, i, level, end)) = stack.pop() {
            ends[level] = end;
            let entries = get_u16(&node, 2) as usize;
            let node_depth = get_u16(&node, 6);
            if i >= entries {
                continue;
            }
            let at = extent::HEADER_LEN + i * extent::ENTRY_LEN;
            let entry = node[at..at + extent::ENTRY_LEN].to_vec();
            let next_start = (i + 1 < entries).then(|| get_u32(&node, at + extent::ENTRY_LEN) as u64);
            stack.push((node, i + 1, level, end));
            if node_depth > 0 {
                let child = ExtentIdx::decode(&entry).leaf;
                let Ok(buf) = self.read_node(child, node_depth - 1).await else {
                    break;
                };
                if level + 1 > depth {
                    break;
                }
                stack.push((buf, 0, level + 1, next_start.unwrap_or(end)));
                continue;
            }
            total += Ex::decode(&entry).len;
            for k in 0..level.min(depth) {
                if counted[k] != Some(ends[k]) {
                    total += 1;
                    counted[k] = Some(ends[k]);
                }
            }
        }
        Ok(total)
    }

    // ---------------------------------------------------------------- records

    async fn add_range(&mut self, buf: &[u8], val: usize) -> R<()> {
        let ino = le32(buf, val);
        self.flush_extents(ino).await?;
        self.read_extents(ino).await?;
        let mut raw = [0u8; extent::ENTRY_LEN];
        for (k, b) in raw.iter_mut().enumerate() {
            *b = buf.get(val + 4 + k).copied().unwrap_or(0);
        }
        self.modify(Ex::decode(&raw), false).await
    }

    async fn del_range(&mut self, buf: &[u8], val: usize) -> R<()> {
        let ino = le32(buf, val);
        self.flush_extents(ino).await?;
        let ex = Ex {
            lblk: le32(buf, val + 4) as u64,
            pblk: 0,
            len: le32(buf, val + 8) as u64,
            uninit: false,
        };
        self.read_extents(ino).await?;
        self.modify(ex, true).await
    }

    /// `ext4_fc_handle_inode`.
    async fn inode_tag(&mut self, buf: &[u8], val: usize) -> R<()> {
        let ino = le32(buf, val);
        let raw_at = val + 4;
        let isz = self.fs.superblock().inode_size as usize;
        let mut inode_len = 128usize;
        if isz > 128 {
            let extra = le16(buf, raw_at + ioff::I_EXTRA_ISIZE) as usize;
            if !(4..=isz - 128).contains(&extra) {
                return fail(format!("fast commit inode {ino} has i_extra_isize {extra}"));
            }
            inode_len += extra;
        }
        self.flush_extents(ino).await?;
        let mut raw = self.read_inode(ino).await?;
        let logged: Vec<u8> = (0..inode_len).map(|k| buf.get(raw_at + k).copied().unwrap_or(0)).collect();
        raw[..I_BLOCK].copy_from_slice(&logged[..I_BLOCK]);
        raw[I_GENERATION..inode_len].copy_from_slice(&logged[I_GENERATION..inode_len]);
        // ext4_fc_replay_fixup_iblocks
        let flags = get_u32(&raw, ioff::I_FLAGS);
        if flags & iflags::EXTENTS != 0 {
            if get_u16(&raw, I_BLOCK) != extent::EXTENT_MAGIC {
                raw[I_BLOCK..I_BLOCK + extent::HEADER_LEN].fill(0);
                put_u16(&mut raw, I_BLOCK, extent::EXTENT_MAGIC);
                put_u16(&mut raw, I_BLOCK + 4, ExtentHeader::max_entries(extent::INLINE_LEN, false));
            }
        } else if flags & iflags::INLINE_DATA != 0 {
            raw[I_BLOCK..I_GENERATION].copy_from_slice(&logged[I_BLOCK..I_GENERATION]);
        }
        let count = self.count_blocks(&mut raw).await?;
        let units = self.iblk_units(&raw, count);
        self.set_i_blocks(&mut raw, units)?;
        self.write_inode(ino, &mut raw).await?;
        let links = get_u16(&raw, ioff::I_LINKS_COUNT);
        let ipg = self.fs.superblock().inodes_per_group;
        let map = self.inode_map((ino - 1) / ipg).await?;
        Filesystem::<D>::set_bit(map, ((ino - 1) % ipg) as u64, links != 0);
        Ok(())
    }

    /// `tl_to_darg`: parent, inode, name.
    fn dentry(buf: &[u8], val: usize, len: usize) -> R<(u32, u32, Vec<u8>)> {
        if len < 8 {
            return fail(format!("fast commit dentry record of {len} bytes"));
        }
        let name: Vec<u8> = (val + 8..val + len).map(|k| buf.get(k).copied().unwrap_or(0)).collect();
        Ok((le32(buf, val), le32(buf, val + 4), name))
    }

    /// `ext4_fc_handle_link_and_create`.
    async fn link_and_create(&mut self, buf: &[u8], val: usize, len: usize) -> R<()> {
        let (parent, ino, name) = Self::dentry(buf, val, len)?;
        self.flush_extents(0).await?;
        let raw = self.read_inode(ino).await?;
        let ft = match get_u16(&raw, ioff::I_MODE) & mode::IFMT {
            mode::IFREG => 1,
            mode::IFDIR => 2,
            mode::IFCHR => 3,
            mode::IFBLK => 4,
            mode::IFIFO => 5,
            mode::IFSOCK => 6,
            // e2fsck 1.47.3 returns EXT2_FT_SYMLINK here without linking,
            // leaving the new symlink unattached. Linked, as the kernel
            // replays it.
            mode::IFLNK => 7,
            m => return fail(format!("fast commit links inode {ino} of mode {m:#o}")),
        };
        // ext2fs_unlink(.., EXT2FS_UNLINK_FORCE): any old entry of that
        // name goes first; that there was none is no error.
        if let Err(Fail::Device(e)) = self.unlink(parent, &name, ino, true).await {
            return Err(Fail::Device(e));
        }
        self.link(parent, &name, ino, ft).await
    }

    async fn unlink_tag(&mut self, buf: &[u8], val: usize, len: usize) -> R<()> {
        let (parent, ino, name) = Self::dentry(buf, val, len)?;
        self.flush_extents(ino).await?;
        self.unlink(parent, &name, ino, false).await
    }

    // ------------------------------------------------------------ directories

    fn filetype(&self) -> bool {
        self.fs.superblock().feature_incompat.contains(IncompatFeatures::FILETYPE)
    }

    fn csum_size(&self) -> usize {
        if self.fs.has_metadata_csum() {
            DIRENT_TAIL_LEN
        } else {
            0
        }
    }

    /// The directory inode, checked as `ext2fs_check_directory` and refused
    /// where this replay cannot follow `ext2fs`.
    async fn dir_inode(&self, dir: u32) -> R<(Vec<u8>, Inode)> {
        let raw = self.read_inode(dir).await?;
        let inode = Inode::decode(&raw, raw.len())?;
        if !inode.is_dir() {
            return fail(format!("fast commit names inode {dir} as a directory, and it is not"));
        }
        if inode.flags & iflags::INLINE_DATA != 0 {
            return fail(format!("directory {dir} holds inline data, which this replay does not edit"));
        }
        Ok((raw, inode))
    }

    /// A directory's blocks in logical order, as `ext2fs_dir_iterate` reads.
    async fn dir_blocks(&self, inode: &Inode) -> R<Vec<u64>> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        self.fs
            .walk_blocks(inode, |b| {
                if b.kind == BlockKind::Data {
                    if let Some(l) = b.logical {
                        out.push((l, b.physical));
                    }
                }
            })
            .await?;
        out.sort();
        Ok(out.into_iter().map(|(_, p)| p).collect())
    }

    fn rec_len(&self, buf: &[u8], at: usize) -> usize {
        let bs = buf.len();
        let len = get_u16(buf, at + 4) as usize;
        if bs < 65536 {
            len
        } else if len == 65535 || len == 0 {
            bs
        } else {
            (len & 65532) | ((len & 3) << 16)
        }
    }

    fn set_rec_len(buf: &mut [u8], at: usize, len: usize) {
        let bs = buf.len();
        let raw = if len < 65536 {
            len
        } else if len == bs {
            if bs == 65536 {
                65535
            } else {
                0
            }
        } else {
            (len & 65532) | ((len >> 16) & 3)
        };
        put_u16(buf, at + 4, raw as u16);
    }

    fn is_tail(&self, buf: &[u8], at: usize) -> bool {
        let cs = self.csum_size();
        cs != 0
            && at == buf.len() - cs
            && get_u16(buf, at + 4) as usize == cs
            && get_u16(buf, at + 6) == NAME_LEN_CSUM
    }

    /// `ext2fs_process_dir_block`'s walk with `DIRENT_FLAG_INCLUDE_EMPTY`:
    /// calls `f(buf, offset)` for each entry but the checksum tail; `f`
    /// answers (changed, abort). Returns (changed, aborted).
    fn walk_dir_block(
        &self,
        buf: &mut [u8],
        mut f: impl FnMut(&mut [u8], usize) -> R<(bool, bool)>,
    ) -> R<(bool, bool)> {
        let bs = buf.len();
        let mut offset = 0usize;
        let mut changed = false;
        while offset < bs - 8 {
            let mut rec = self.rec_len(buf, offset);
            let name_len = buf[offset + 6] as usize;
            if offset + rec > bs || rec < 8 || rec % 4 != 0 || name_len + 8 > rec {
                return fail("directory block is corrupt");
            }
            if !(get_u32(buf, offset) == 0 && self.is_tail(buf, offset)) {
                let (c, abort) = f(buf, offset)?;
                if c {
                    rec = self.rec_len(buf, offset);
                    changed = true;
                }
                if abort {
                    return Ok((changed, true));
                }
            }
            offset += rec;
        }
        Ok((changed, false))
    }

    /// `ext2fs_write_dir_block4`: stamp the leaf or index checksum, then write.
    async fn write_dir_block(&self, pblk: u64, buf: &mut [u8], dir: u32, generation: u32) -> R<()> {
        if self.fs.has_metadata_csum() {
            let bs = buf.len();
            if crate::structs::dirent::block_csum(buf).is_some()
                && get_u16(buf, bs - DIRENT_TAIL_LEN + 6) == NAME_LEN_CSUM
            {
                self.fs.stamp_dir_block(buf, dir, generation);
            } else if let Some(off) = htree::count_offset(buf, bs) {
                htree::stamp_csum(buf, bs, self.fs.csum_seed(), dir, generation, off);
            }
            // Neither: e2fsck, ignoring checksum errors here, writes as is.
        }
        self.fs.write_block(pblk, buf).await?;
        Ok(())
    }

    /// `ext2fs_unlink`.
    async fn unlink(&mut self, dir: u32, name: &[u8], ino: u32, force: bool) -> R<()> {
        let (_, inode) = self.dir_inode(dir).await?;
        let blocks = self.dir_blocks(&inode).await?;
        let mut prev: Option<usize> = None;
        for pblk in blocks {
            let mut buf = self.fs.read_block(pblk).await?;
            let (changed, done) = self.walk_dir_block(&mut buf, |b, offset| {
                let p = prev.replace(offset);
                let entry_ino = get_u32(b, offset);
                let len = b[offset + 6] as usize;
                if len != name.len() || b[offset + 8..offset + 8 + len] != name[..] {
                    return Ok((false, false));
                }
                if !force && ino != 0 {
                    if entry_ino != ino {
                        return Ok((false, false));
                    }
                } else if entry_ino == 0 {
                    return Ok((false, false));
                }
                if offset != 0 {
                    let p = p.unwrap_or(0);
                    let merged = get_u16(b, p + 4).wrapping_add(get_u16(b, offset + 4));
                    put_u16(b, p + 4, merged);
                } else {
                    put_u32(b, offset, 0);
                }
                Ok((true, true))
            })?;
            if changed {
                self.write_dir_block(pblk, &mut buf, dir, inode.generation).await?;
            }
            if done {
                return Ok(());
            }
        }
        fail(format!("no entry {} in directory {dir} to unlink", String::from_utf8_lossy(name)))
    }

    /// `link_proc` over one block: (changed, done).
    fn link_block(&self, buf: &mut [u8], name: &[u8], ino: u32, ft: u8) -> R<(bool, bool)> {
        let bs = buf.len();
        let cs = self.csum_size();
        let want = crate::structs::dirent::rec_len(name.len());
        let filetype = self.filetype();
        let mut done = false;
        let (changed, _) = self.walk_dir_block(buf, |b, offset| {
            let mut ret = false;
            let mut curr = self.rec_len(b, offset);
            let next = offset + curr;
            if next + 8 <= bs
                && (next as isize) < bs as isize - (8 + cs) as isize
                && get_u32(b, next) == 0
                && next + get_u16(b, next + 4) as usize <= bs
            {
                curr += get_u16(b, next + 4) as usize;
                Self::set_rec_len(b, offset, curr);
                ret = true;
            }
            if get_u32(b, offset) != 0 {
                let min = crate::structs::dirent::rec_len(b[offset + 6] as usize);
                if curr < min + want {
                    return Ok((ret, false));
                }
                Self::set_rec_len(b, offset, min);
                let n = offset + min;
                put_u32(b, n, 0);
                b[n + 6] = 0;
                b[n + 7] = 0;
                Self::set_rec_len(b, n, curr - min);
                return Ok((true, false));
            }
            if curr < want {
                return Ok((ret, false));
            }
            put_u32(b, offset, ino);
            b[offset + 6] = name.len() as u8;
            b[offset + 8..offset + 8 + name.len()].copy_from_slice(name);
            if filetype {
                b[offset + 7] = ft;
            }
            done = true;
            Ok((true, true))
        })?;
        Ok((changed, done))
    }

    /// `ext2fs_link`, without `EXT2FS_LINK_EXPAND`.
    async fn link(&mut self, dir: u32, name: &[u8], ino: u32, ft: u8) -> R<()> {
        let (raw, inode) = self.dir_inode(dir).await?;
        if inode.flags & iflags::INDEX != 0 {
            return self.dx_link(dir, raw, name, ino, ft).await;
        }
        for pblk in self.dir_blocks(&inode).await? {
            let mut buf = self.fs.read_block(pblk).await?;
            let (changed, done) = self.link_block(&mut buf, name, ino, ft)?;
            if changed {
                self.write_dir_block(pblk, &mut buf, dir, inode.generation).await?;
            }
            if done {
                return Ok(());
            }
        }
        fail(format!("no space in directory {dir} for {}", String::from_utf8_lossy(name)))
    }

    /// `load_logical_dir_block`: a block of the directory by logical number,
    /// refused if unwritten.
    async fn dir_block(&self, inode: &Inode, lblk: u64) -> R<(u64, Vec<u8>)> {
        match self.fs.map_block(inode, lblk).await? {
            Some(m) if !m.unwritten => Ok((m.physical, self.fs.read_block(m.physical).await?)),
            _ => fail(format!("directory block {lblk} is not mapped")),
        }
    }

    fn htree_levels(&self) -> usize {
        if self.fs.superblock().feature_incompat.contains(IncompatFeatures::LARGEDIR) {
            3
        } else {
            2
        }
    }

    /// `dx_lookup`: the index frames from the root down to the leaf's parent.
    async fn dx_lookup(&self, inode: &Inode, name: &[u8]) -> R<(Vec<Frame>, u8)> {
        let bs = self.fs.block_size() as usize;
        let (pblk, buf) = self.dir_block(inode, 0).await?;
        let alg = htree::root_hash_version(&buf);
        if alg > htree::version::TEA {
            return fail(format!("directory hash version {alg} is not supported"));
        }
        let alg = htree::version_for(alg, self.fs.superblock().flags);
        let levels = htree::indirect_levels(&buf) as usize;
        if levels >= self.htree_levels() {
            return fail("directory index is too deep");
        }
        if inode.flags & 0x4000_0000 != 0 {
            return fail("casefolded directory names are not supported in fast commit replay");
        }
        let hash = htree::dirhash(alg, name, &self.fs.superblock().hash_seed).0;
        let mut frames: Vec<Frame> = Vec::new();
        let mut next = (pblk, buf);
        for level in 0..=levels {
            let (pblk, buf) = if level == 0 {
                core::mem::take(&mut next)
            } else {
                let prev = frames.last().unwrap();
                let lblk = htree::entry(&prev.buf, prev.count_off, prev.at).1 & 0x0fff_ffff;
                self.dir_block(inode, lblk as u64).await?
            };
            let Some(count_off) = htree::count_offset(&buf, bs) else {
                return fail("directory index block has no count");
            };
            let count = htree::count(&buf, count_off) as usize;
            let limit = get_u16(&buf, count_off) as usize;
            if count == 0 || count > limit {
                return fail("directory index block count is out of range");
            }
            let at = htree::find(&buf, count_off, hash)?;
            frames.push(Frame {
                pblk,
                buf,
                count_off,
                at,
            });
        }
        Ok((frames, alg))
    }

    /// `dx_link`.
    async fn dx_link(&mut self, dir: u32, mut raw: Vec<u8>, name: &[u8], ino: u32, ft: u8) -> R<()> {
        let mut restart = 0usize;
        loop {
            let inode = Inode::decode(&raw, raw.len())?;
            let (mut frames, alg) = self.dx_lookup(&inode, name).await?;
            let last = frames.last().unwrap();
            let lblk = (htree::entry(&last.buf, last.count_off, last.at).1 & 0x0fff_ffff) as u64;
            let (leaf_pblk, mut leaf) = self.dir_block(&inode, lblk).await?;
            let (changed, done) = self.link_block(&mut leaf, name, ino, ft)?;
            if changed {
                self.write_dir_block(leaf_pblk, &mut leaf, dir, inode.generation).await?;
            }
            if done {
                return Ok(());
            }
            if restart >= frames.len() {
                return fail(format!("no space in directory {dir} for {}", String::from_utf8_lossy(name)));
            }
            self.dx_grow_tree(dir, &mut raw, &mut frames, alg, leaf, leaf_pblk).await?;
            restart += 1;
        }
    }

    fn dx_limit(&self) -> u16 {
        let bs = self.fs.block_size() as usize;
        let tail = if self.fs.has_metadata_csum() { DX_TAIL_LEN } else { 0 };
        ((bs - (8 + tail)) / htree::ENTRY_LEN) as u16
    }

    /// `dx_insert_entry`: after the frame's current entry.
    async fn dx_insert_entry(&self, frame: &mut Frame, hash: u32, lblk: u32, dir: u32, generation: u32) -> R<()> {
        let count = htree::count(&frame.buf, frame.count_off) as usize;
        let new = frame.at + 1;
        let from = frame.count_off + new * htree::ENTRY_LEN;
        let to = frame.count_off + count * htree::ENTRY_LEN;
        frame.buf.copy_within(from..to, from + htree::ENTRY_LEN);
        put_u32(&mut frame.buf, from, hash);
        put_u32(&mut frame.buf, from + 4, lblk);
        htree::set_count(&mut frame.buf, frame.count_off, (count + 1) as u16);
        let pblk = frame.pblk;
        self.write_dir_block(pblk, &mut frame.buf, dir, generation).await
    }

    /// `dx_grow_tree`.
    async fn dx_grow_tree(
        &mut self,
        dir: u32,
        raw: &mut [u8],
        frames: &mut [Frame],
        alg: u8,
        mut buf: Vec<u8>,
        leaf_pblk: u64,
    ) -> R<()> {
        let bs = self.fs.block_size() as usize;
        let levels = frames.len();
        let room = (0..levels).rev().find(|&l| {
            let f = &frames[l];
            htree::count(&f.buf, f.count_off) < get_u16(&f.buf, f.count_off)
        });
        if room.is_none() && levels >= self.htree_levels() {
            return fail(format!("directory {dir}'s index is full"));
        }
        let size = Self::i_size(raw);
        let lblk = size / bs as u64;
        let new_size = size + bs as u64;
        if new_size >= 0x8000_0000 {
            return fail(format!("directory {dir} would grow past 2 GiB"));
        }
        put_u32(raw, ioff::I_SIZE, new_size as u32);
        self.falloc_dir_block(dir, raw, lblk).await?;
        self.write_inode(dir, raw).await?;
        let inode = Inode::decode(raw, raw.len())?;
        let generation = inode.generation;
        let Some(m) = self.fs.map_block(&inode, lblk).await? else {
            return fail("new directory block is not mapped");
        };
        let pblk = m.physical;
        if room == Some(levels - 1) {
            return self
                .dx_split_leaf(dir, generation, frames, alg, &buf, leaf_pblk, lblk as u32, pblk)
                .await;
        }
        put_u32(&mut buf, 0, 0);
        buf[6] = 0;
        buf[7] = 0;
        Self::set_rec_len(&mut buf, 0, bs);
        let child = room.map_or(0, |i| i + 1);
        let count = htree::count(&frames[child].buf, frames[child].count_off) as usize;
        match room {
            None => {
                let f = &mut frames[0];
                let src = f.count_off;
                buf[8..8 + count * htree::ENTRY_LEN].copy_from_slice(&f.buf[src..src + count * htree::ENTRY_LEN]);
                put_u16(&mut buf, 8, self.dx_limit());
                htree::set_count(&mut f.buf, f.count_off, 1);
                put_u32(&mut f.buf, f.count_off + 4, lblk as u32);
                f.buf[htree::ROOT_INFO_OFFSET + 6] += 1;
            }
            Some(i) => {
                let count1 = count / 2;
                let count2 = count - count1;
                let f = &mut frames[i + 1];
                let split_hash = htree::entry(&f.buf, f.count_off, count1).0;
                let src = f.count_off + count1 * htree::ENTRY_LEN;
                buf[8..8 + count2 * htree::ENTRY_LEN].copy_from_slice(&f.buf[src..src + count2 * htree::ENTRY_LEN]);
                htree::set_count(&mut buf, 8, count2 as u16);
                put_u16(&mut buf, 8, self.dx_limit());
                htree::set_count(&mut f.buf, f.count_off, count1 as u16);
                self.dx_insert_entry(&mut frames[i], split_hash, lblk as u32, dir, generation).await?;
            }
        }
        let f = &mut frames[child];
        let fp = f.pblk;
        self.write_dir_block(fp, &mut f.buf, dir, generation).await?;
        self.write_dir_block(pblk, &mut buf, dir, generation).await
    }

    /// `dx_split_leaf`.
    #[allow(clippy::too_many_arguments)]
    async fn dx_split_leaf(
        &self,
        dir: u32,
        generation: u32,
        frames: &mut [Frame],
        alg: u8,
        buf: &[u8],
        leaf_pblk: u64,
        new_lblk: u32,
        new_pblk: u64,
    ) -> R<()> {
        let bs = buf.len();
        let seed = self.fs.superblock().hash_seed;
        let mut map: Vec<(u32, usize, usize)> = Vec::new(); // (hash, off, size)
        let mut offset = 0usize;
        while offset < bs {
            // Each record whole inside the block and its name inside the
            // record, as `ext2fs_read_dir_block4` has checked the block the
            // C reaches here with: a corrupt leaf fails the replay, it does
            // not read past the buffer.
            if offset + 8 > bs {
                return fail("directory block is corrupt");
            }
            let rec = self.rec_len(buf, offset);
            let len = buf[offset + 6] as usize;
            if rec < 8 || rec % 4 != 0 || rec > bs - offset || 8 + len > rec {
                return fail("directory block is corrupt");
            }
            if len > 0 && get_u32(buf, offset) != 0 {
                let hash = htree::dirhash(alg, &buf[offset + 8..offset + 8 + len], &seed).0;
                map.push((hash, offset, rec));
            }
            offset += rec;
        }
        map.sort_by_key(|m| m.0);
        let mut move_size = 0usize;
        let mut i = map.len();
        while i > 0 {
            if move_size + map[i - 1].2 / 2 > bs / 2 {
                break;
            }
            move_size += map[i - 1].2;
            i -= 1;
        }
        if i == 0 || i == map.len() {
            return fail("cannot split a directory leaf");
        }
        let mut buf2 = vec![0u8; bs];
        self.dx_move_dirents(&map[i..], buf, &mut buf2);
        self.write_dir_block(new_pblk, &mut buf2, dir, generation).await?;
        self.dx_move_dirents(&map[..i], buf, &mut buf2);
        self.write_dir_block(leaf_pblk, &mut buf2, dir, generation).await?;
        let continued = (map[i].0 == map[i - 1].0) as u32;
        let last = frames.len() - 1;
        self.dx_insert_entry(&mut frames[last], map[i].0 + continued, new_lblk, dir, generation)
            .await
    }

    /// `dx_move_dirents`.
    fn dx_move_dirents(&self, map: &[(u32, usize, usize)], from: &[u8], to: &mut [u8]) {
        let bs = to.len();
        let cs = self.csum_size();
        let mut pos = 0usize;
        let mut last = 0usize;
        for &(_, off, _) in map {
            let rec = crate::structs::dirent::rec_len(from[off + 6] as usize);
            to[pos..pos + rec].copy_from_slice(&from[off..off + rec]);
            Self::set_rec_len(to, pos, rec);
            pos += rec;
            last = rec;
        }
        pos -= last;
        Self::set_rec_len(to, pos, bs - pos - cs);
        if cs != 0 {
            crate::structs::dirent::write_tail_header(&mut to[bs - cs..]);
        }
    }

    /// `ext2fs_fallocate(fs, EXT2_FALLOCATE_FORCE_INIT |
    /// EXT2_FALLOCATE_ZERO_BLOCKS, dir, diri, 0, lblk, 1)` for a directory
    /// growing by its next block: an initialized block after its last
    /// extent, lengthening that extent when the block after it is free
    /// (`ext_falloc_helper`'s cluster fill and `try_left`), otherwise a new
    /// extent at the first free block from there.
    async fn falloc_dir_block(&mut self, dir: u32, raw: &mut [u8], lblk: u64) -> R<()> {
        let inode = Inode::decode(raw, raw.len())?;
        if self.fs.map_block(&inode, lblk).await?.is_some() {
            return Ok(());
        }
        if Self::open_tree(raw).is_none() {
            return fail(format!("directory {dir} is not extent-mapped"));
        }
        let mut tree = Tree {
            path: vec![Node {
                pblk: 0,
                buf: raw[I_BLOCK..I_BLOCK + extent::INLINE_LEN].to_vec(),
            }],
            added: 0,
        };
        while tree.path.last().unwrap().depth() > 0 {
            let node = tree.path.last().unwrap();
            let n = node.entries();
            if n == 0 {
                return fail(format!("directory {dir} has an empty extent node"));
            }
            let child = ExtentIdx::decode(&node.buf[node.slot(n - 1)..]).leaf;
            let depth = node.depth() - 1;
            let buf = self.read_node(child, depth).await?;
            tree.path.push(Node { pblk: child, buf });
        }
        let leaf = tree.path.last().unwrap();
        if leaf.entries() == 0 {
            return fail(format!("directory {dir} has no extents"));
        }
        let left_slot = leaf.slot(leaf.entries() - 1);
        let mut left = Ex::decode(&leaf.buf[left_slot..left_slot + extent::ENTRY_LEN]);
        if lblk < left.lblk + left.len {
            return fail(format!("directory {dir} would grow inside its extent tree"));
        }
        let adjacent = left.lblk + left.len == lblk;
        let ratio = self.ratio();
        let mask = self.mask();
        let max_init = INIT_MAX_LEN as u64 & !mask;
        let max_uninit = (INIT_MAX_LEN as u64 - 1) & !mask;
        let eof_blk = Self::i_size(raw) / self.fs.block_size() as u64;
        let bs = self.fs.block_size() as usize;
        let goal = left.pblk + (lblk - left.lblk);
        let mut alloc_goal = (goal & !mask) | (lblk & mask);
        let mut start = lblk;
        let mut range_len = 1u64;
        let mut iblk_add = 0u64;
        let mut left_changed = false;

        if adjacent && ratio > 1 {
            let cap = if left.uninit { max_uninit } else { max_init };
            let fillable = cap.saturating_sub(left.len).min(range_len);
            let mut fill = ((ratio - (start & mask)) & mask).min(fillable);
            let x = left.lblk + left.len - 1;
            if eof_blk >= x && eof_blk <= x + fill {
                fill = eof_blk - x;
            }
            if fillable > 0 && fill > 0 {
                left.len += fill;
                start += fill;
                range_len -= fill;
                alloc_goal += fill;
                left_changed = true;
                if !left.uninit {
                    for b in left.pblk + left.len - fill..left.pblk + left.len {
                        self.fs.write_block(b, &vec![0u8; bs]).await?;
                    }
                }
            }
        }
        if adjacent && !left.uninit && range_len > 0 {
            let mut fillable = max_init.saturating_sub(left.len).min(range_len);
            let x = left.lblk + left.len - 1;
            if eof_blk >= x && eof_blk <= x + fillable {
                fillable = eof_blk - x;
            }
            let at = left.pblk + left.len;
            let free = fillable > 0 && {
                let mut ok = true;
                for b in at..at + fillable {
                    if !self.cluster_free(b).await? {
                        ok = false;
                        break;
                    }
                }
                ok
            };
            if free {
                self.claim(at, fillable, &mut iblk_add).await?;
                left.len += fillable;
                start += fillable;
                range_len -= fillable;
                left_changed = true;
                for b in at..at + fillable {
                    self.fs.write_block(b, &vec![0u8; bs]).await?;
                }
            }
        }
        if left_changed {
            let leaf = tree.path.last_mut().unwrap();
            leaf.buf[left_slot..left_slot + extent::ENTRY_LEN].copy_from_slice(&left.encode());
        }
        let mut evicted = Vec::new();
        if range_len > 0 {
            let fill = start & mask;
            let want = (range_len + fill).min(max_init);
            let (pblk, plen) = self.new_range(alloc_goal & !mask, want).await?;
            self.claim(pblk, plen, &mut iblk_add).await?;
            let new = Ex {
                lblk: start,
                pblk: pblk + fill,
                len: plen - fill,
                uninit: false,
            };
            self.append(&mut tree, &mut evicted, dir, &new.encode()).await?;
            for b in pblk..pblk + plen {
                self.fs.write_block(b, &vec![0u8; bs]).await?;
            }
        }
        let generation = get_u32(raw, I_GENERATION);
        self.write_nodes(dir, generation, &tree, &evicted).await?;
        raw[I_BLOCK..I_BLOCK + extent::INLINE_LEN].copy_from_slice(&tree.path[0].buf);
        let add = self.iblk_units(raw, tree.added) + iblk_add;
        let b = self.i_blocks(raw) + add;
        self.set_i_blocks(raw, b)
    }

    /// `claim_range`: mark the clusters and count them toward `i_blocks`.
    async fn claim(&mut self, start: u64, len: u64, iblk_add: &mut u64) -> R<()> {
        let clusters = len.div_ceil(self.ratio());
        self.mark_range(start, clusters * self.ratio(), true).await?;
        let per = self.fs.block_size() as u64 / 512 * self.ratio();
        *iblk_add += clusters * per;
        Ok(())
    }

    /// `ext2fs_new_range(fs, 0, goal, len, ..)`: the first free block at or
    /// after `goal` (then from the start) and the free run after it, up to
    /// `len`.
    async fn new_range(&mut self, goal: u64, len: u64) -> R<(u64, u64)> {
        let start = self.new_block(goal).await?;
        let count = self.fs.superblock().blocks_count;
        let mut plen = 0u64;
        let mut b = start;
        while plen < len && b < count && self.cluster_free(b).await? {
            let step = (self.ratio() - (b & self.mask())).min(len - plen);
            plen += step;
            b += step;
        }
        Ok((start, plen.max(1)))
    }

    // ----------------------------------------------------------------- finish

    /// The end of the replay: `ext2fs_calculate_summary_stats(fs, 0)`, the
    /// bitmaps written, `ext2fs_set_gdt_csum`, the state put back, flushed.
    async fn finish(&mut self) -> R<()> {
        self.flush_extents(0).await?;
        let groups = self.fs.group_count();
        let ipg = self.fs.superblock().inodes_per_group;
        let cpg = self.fs.superblock().clusters_per_group as u64;
        let bpg = self.fs.superblock().blocks_per_group;
        let ratio = self.ratio();
        let csum_flag = self.csum_flag();
        let bs = self.fs.block_size() as usize;
        let blocks_count = self.fs.superblock().blocks_count;
        let fdb = self.fs.superblock().first_data_block as u64;
        let mut free_blocks_total = 0u64;
        let mut free_inodes_total = 0u64;
        for g in 0..groups {
            let last = g == groups - 1;
            // Blocks: counted a block at a time against its cluster's bit, as
            // the library counts (under bigalloc, blocks, not clusters).
            let map = match self.block_maps.get(&g) {
                Some(m) => m.clone(),
                None => self.read_block_bitmap(g).await?,
            };
            let in_group = self.fs.group_block_count(g) as u64;
            let mut free = 0u64;
            let mut used_any = false;
            let clusters = in_group.div_ceil(ratio);
            for c in 0..clusters {
                let blocks = ratio.min(in_group - c * ratio);
                if Filesystem::<D>::test_bit(&map, c) {
                    used_any = true;
                } else {
                    free += blocks;
                }
            }
            free_blocks_total += free;
            {
                let d = &mut self.fs.group_descs_mut()[g as usize];
                d.free_blocks_count = free as u32;
                if !used_any && !last {
                    d.flags |= bg_flags::BLOCK_UNINIT;
                } else {
                    d.flags &= !bg_flags::BLOCK_UNINIT;
                }
            }
            // Inodes.
            let imap = match self.inode_maps.get(&g) {
                Some(m) => m.clone(),
                None => self.read_inode_bitmap(g).await?,
            };
            let mut ifree = 0u32;
            let mut last_used = 0u32;
            for i in 0..ipg {
                if Filesystem::<D>::test_bit(&imap, i as u64) {
                    last_used = i + 1;
                } else {
                    ifree += 1;
                }
            }
            free_inodes_total += ifree as u64;
            {
                let d = &mut self.fs.group_descs_mut()[g as usize];
                if last_used > 0 {
                    d.flags &= !bg_flags::INODE_UNINIT;
                    // `ipg - (last_allocated % ipg)`, the global inode
                    // number: "all unused" when the group's last inode is in
                    // use. Under group checksums set_gdt_csum puts it right
                    // below; without them nothing reads the field.
                    d.itable_unused = ipg - (last_used % ipg);
                } else {
                    d.flags |= bg_flags::INODE_UNINIT;
                    d.itable_unused = 0;
                }
                d.free_inodes_count = ifree;
            }
            // write_bitmaps: block bitmap unless BLOCK_UNINIT under checksums,
            // its padding set, the rest of the block 0xff.
            let d = self.fs.group_descs()[g as usize];
            if !(csum_flag && d.flags & bg_flags::BLOCK_UNINIT != 0) {
                let nbytes = (cpg / 8) as usize;
                let mut out = vec![0xffu8; bs];
                out[..nbytes].copy_from_slice(&map[..nbytes]);
                if last {
                    let nbits = ((blocks_count - fdb) % bpg as u64).div_ceil(ratio);
                    if nbits > 0 {
                        for j in nbits..(bs as u64 * 8) {
                            Filesystem::<D>::set_bit(&mut out, j, true);
                        }
                    }
                }
                let mut d = self.fs.group_descs()[g as usize];
                self.fs.stamp_bitmap_csum(&mut d, &out[..nbytes], true);
                self.fs.group_descs_mut()[g as usize] = d;
                if d.block_bitmap != 0 && d.block_bitmap < blocks_count {
                    self.fs.write_block(d.block_bitmap, &out).await?;
                }
            }
            let d = self.fs.group_descs()[g as usize];
            if !(csum_flag && d.flags & bg_flags::INODE_UNINIT != 0) {
                let nbytes = (ipg / 8) as usize;
                let mut out = vec![0xffu8; bs];
                out[..nbytes].copy_from_slice(&imap[..nbytes]);
                let mut d = self.fs.group_descs()[g as usize];
                self.fs.stamp_bitmap_csum(&mut d, &out[..nbytes], false);
                self.fs.group_descs_mut()[g as usize] = d;
                if d.inode_bitmap != 0 && d.inode_bitmap < blocks_count {
                    self.fs.write_block(d.inode_bitmap, &out).await?;
                }
            }
            // ext2fs_set_gdt_csum
            if csum_flag {
                let d = &mut self.fs.group_descs_mut()[g as usize];
                if d.free_blocks_count == bpg && !last {
                    d.flags |= bg_flags::BLOCK_UNINIT;
                }
                if d.free_inodes_count == ipg {
                    d.flags |= bg_flags::INODE_UNINIT;
                    d.itable_unused = ipg;
                } else {
                    d.flags &= !bg_flags::INODE_UNINIT;
                    d.itable_unused = ipg - last_used;
                }
            }
        }
        let sb = self.fs.superblock_mut();
        sb.free_blocks_count = free_blocks_total << self.bits;
        sb.free_inodes_count = free_inodes_total as u32;
        sb.state = self.saved_state;
        self.fs.flush_superblock().await?;
        self.fs.flush_primary_group_descs().await?;
        Ok(())
    }
}

/// One level of an htree lookup (`struct dx_frame`).
#[derive(Debug, Default)]
struct Frame {
    pblk: u64,
    buf: Vec<u8>,
    count_off: usize,
    at: usize,
}

#[cfg(test)]
mod tests;
