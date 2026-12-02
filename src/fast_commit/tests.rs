//! Fast-commit scan and replay (#21).
//!
//! The areas here are written as the kernel's `ext4_fc_perform_commit`
//! writes them: a head, the dentry and inode records, a tail carrying the
//! crc32c of everything since the last tail, padding to the block's end
//! where a record does not fit. The replayed filesystem must check clean
//! here and, where e2fsprogs is on the host, replay byte for byte as
//! `e2fsck -fy` replays it.

use super::*;
use crate::device::{FileDevice, MemDevice};
use crate::format::format;
use crate::fsck::{check, FsckOptions};
use crate::journal::{jbd2_incompat, off as joff, JOURNAL_SB_LEN};
use crate::params::{Params, Profile};
use crate::recovery::Journal;
use crate::structs::superblock::ino as sb_ino;
use crate::features::IncompatFeatures;

const MIB: u64 = 1024 * 1024;

fn put_u32_be(buf: &mut [u8], at: usize, v: u32) {
    buf[at..at + 4].copy_from_slice(&v.to_be_bytes());
}

/// Write the journal superblock, its checksum restamped under csum v2/v3.
async fn write_jsb<D: BlockDevice>(fs: &Filesystem<D>, block: u64, sb: &mut [u8], incompat: u32) {
    put_u32_be(sb, joff::S_FEATURE_INCOMPAT, incompat);
    if incompat & (jbd2_incompat::CSUM_V2 | jbd2_incompat::CSUM_V3) != 0 {
        sb[joff::S_CHECKSUM..joff::S_CHECKSUM + 4].fill(0);
        let c = csum::crc32c(!0, &sb[..JOURNAL_SB_LEN]);
        put_u32_be(sb, joff::S_CHECKSUM, c);
    }
    fs.write_block(block, sb).await.unwrap();
}

/// A fast-commit area being written.
struct Area {
    bs: usize,
    tid: u32,
    blocks: Vec<Vec<u8>>,
    at: usize,
    crc: u32,
}

impl Area {
    fn new(bs: usize, tid: u32) -> Self {
        let mut a = Self {
            bs,
            tid,
            blocks: vec![vec![0u8; bs]],
            at: 0,
            crc: 0,
        };
        let mut head = [0u8; 8];
        put_u32(&mut head, 4, tid);
        a.record(tag::HEAD, &head);
        a
    }

    fn raw(&mut self, t: u16, val: &[u8]) -> (usize, usize) {
        let block = self.blocks.len() - 1;
        let at = self.at;
        let buf = &mut self.blocks[block];
        put_u16(buf, at, t);
        put_u16(buf, at + 2, val.len() as u16);
        buf[at + 4..at + 4 + val.len()].copy_from_slice(val);
        self.at += 4 + val.len();
        (block, at)
    }

    /// One record, padding the block out first if it does not fit with room
    /// for a tail after it.
    fn record(&mut self, t: u16, val: &[u8]) {
        if self.at + 4 + val.len() + 12 > self.bs {
            let pad = vec![0u8; self.bs - self.at - 4];
            let (b, at) = self.raw(tag::PAD, &pad);
            self.crc = csum::crc32c(self.crc, &self.blocks[b][at..at + 4 + pad.len()]);
            self.blocks.push(vec![0u8; self.bs]);
            self.at = 0;
        }
        let (b, at) = self.raw(t, val);
        self.crc = csum::crc32c(self.crc, &self.blocks[b][at..at + 4 + val.len()]);
    }

    /// The tail closing a fast commit; `spoil` writes a wrong checksum.
    fn tail(&mut self, spoil: bool) {
        let mut val = [0u8; 8];
        put_u32(&mut val, 0, self.tid);
        let (b, at) = self.raw(tag::TAIL, &val);
        let crc = csum::crc32c(self.crc, &self.blocks[b][at..at + 8]);
        put_u32(&mut self.blocks[b], at + 8, if spoil { !crc } else { crc });
        self.crc = 0;
    }

    fn inode(&mut self, ino: u32, raw: &[u8]) {
        let mut val = ino.to_le_bytes().to_vec();
        val.extend_from_slice(raw);
        self.record(tag::INODE, &val);
    }

    fn dentry(&mut self, t: u16, parent: u32, ino: u32, name: &[u8]) {
        let mut val = parent.to_le_bytes().to_vec();
        val.extend_from_slice(&ino.to_le_bytes());
        val.extend_from_slice(name);
        self.record(t, &val);
    }

    fn add_range(&mut self, ino: u32, lblk: u32, len: u16, pblk: u64) {
        let mut val = ino.to_le_bytes().to_vec();
        let mut ex = [0u8; extent::ENTRY_LEN];
        Extent {
            block: lblk,
            len,
            start: pblk,
        }
        .encode_into(&mut ex);
        val.extend_from_slice(&ex);
        self.record(tag::ADD_RANGE, &val);
    }

    fn del_range(&mut self, ino: u32, lblk: u32, len: u32) {
        let mut val = ino.to_le_bytes().to_vec();
        val.extend_from_slice(&lblk.to_le_bytes());
        val.extend_from_slice(&len.to_le_bytes());
        self.record(tag::DEL_RANGE, &val);
    }
}

/// A regular file's inode as the kernel logs it: `128 + i_extra_isize`
/// bytes, an empty extent root.
fn file_inode(inode_size: usize, size: u64, links: u16) -> Vec<u8> {
    let len = if inode_size > 128 { 128 + 32 } else { 128 };
    let mut raw = vec![0u8; len];
    put_u16(&mut raw, ioff::I_MODE, mode::IFREG | 0o644);
    put_u32(&mut raw, ioff::I_SIZE, size as u32);
    for t in [ioff::I_ATIME, ioff::I_CTIME, ioff::I_MTIME] {
        put_u32(&mut raw, t, 1_700_000_100);
    }
    put_u16(&mut raw, ioff::I_LINKS_COUNT, links);
    put_u32(&mut raw, ioff::I_FLAGS, iflags::EXTENTS);
    put_u16(&mut raw, I_BLOCK, extent::EXTENT_MAGIC);
    put_u16(&mut raw, I_BLOCK + 4, 4);
    put_u32(&mut raw, I_GENERATION, 0x5eed);
    if links == 0 {
        put_u32(&mut raw, ioff::I_DTIME, 1_700_000_200);
    }
    if len > 128 {
        put_u16(&mut raw, ioff::I_EXTRA_ISIZE, 32);
    }
    raw
}

/// The journal set up as a kernel leaves it after a fast commit: the log
/// started (and empty), `FAST_COMMIT` in the journal's features, the area
/// written, needs_recovery set.
async fn install<D: BlockDevice>(fs: &mut Filesystem<D>, area: &Area) {
    let journal = Journal::open(fs).await.unwrap().unwrap();
    let inode = fs.read_inode(sb_ino::JOURNAL).await.unwrap();
    let maxlen = journal.header.maxlen;
    let num_fc = match journal.header.num_fc_blks {
        0 => DEFAULT_FC_BLOCKS,
        n => n,
    };
    let fc_first = maxlen - num_fc + 1;
    for (i, buf) in area.blocks.iter().enumerate() {
        let m = fs.map_block(&inode, fc_first as u64 + i as u64).await.unwrap().unwrap();
        fs.write_block(m.physical, buf).await.unwrap();
    }
    let first = fs.map_block(&inode, 0).await.unwrap().unwrap().physical;
    let mut sb = fs.read_block(first).await.unwrap();
    let incompat = journal.header.feature_incompat | jbd2_incompat::FAST_COMMIT;
    put_u32_be(&mut sb, joff::S_START, journal.header.first);
    write_jsb(fs, first, &mut sb, incompat).await;
    fs.superblock_mut().feature_incompat.insert(IncompatFeatures::RECOVER);
    fs.flush_superblock().await.unwrap();
}

fn params() -> Params {
    Params::new(Profile::Ext4)
        .features("fast_commit")
        .uuid(*b"0123456789abcdef")
        .mkfs_time(1_700_000_000)
}

/// The commit every replay test logs: `fcfile` (inode 20, blocks
/// `data..data+4`, the last two then punched out), and `gone` (inode 21),
/// created and unlinked again.
async fn scenario<D: BlockDevice>(fs: &mut Filesystem<D>) -> (u64, Vec<u8>) {
    let bs = fs.block_size() as usize;
    let isz = fs.superblock().inode_size as usize;
    let data = fs.superblock().blocks_count - 100;
    let mut contents = Vec::new();
    for i in 0..2u8 {
        let block = vec![0xa0 + i; bs];
        fs.write_block(data + i as u64, &block).await.unwrap();
        contents.extend(block);
    }
    let tid = Journal::open(fs).await.unwrap().unwrap().header.sequence;
    let mut area = Area::new(bs, tid);
    area.inode(20, &file_inode(isz, 0, 1));
    area.dentry(tag::CREAT, 2, 20, b"fcfile");
    area.add_range(20, 0, 4, data);
    area.del_range(20, 2, 2);
    area.inode(20, &file_inode(isz, 2 * bs as u64, 1));
    area.inode(21, &file_inode(isz, 0, 1));
    area.dentry(tag::CREAT, 2, 21, b"gone");
    area.dentry(tag::UNLINK, 2, 21, b"gone");
    area.inode(21, &file_inode(isz, 0, 0));
    area.tail(false);
    install(fs, &area).await;
    (data, contents)
}

#[test]
fn the_scan_counts_records_up_to_the_last_good_tail() {
    let bs = 1024;
    let mut area = Area::new(bs, 7);
    area.inode(20, &file_inode(256, 0, 1));
    area.tail(false);
    area.inode(21, &file_inode(256, 0, 1));
    area.tail(true);
    let mut scan = Scan::default();
    // Head, inode, tail; the second commit fails its checksum and ends it.
    assert_eq!(scan.block(&area.blocks[0], 0, 7), Step::Stop);
    assert_eq!(scan.num_tags, 3);
}

#[test]
fn the_scan_fails_without_a_good_tail_or_on_the_wrong_transaction() {
    let mut area = Area::new(1024, 7);
    area.inode(20, &file_inode(256, 0, 1));
    area.tail(true);
    assert!(matches!(Scan::default().block(&area.blocks[0], 0, 7), Step::Fail(_)));
    let mut area = Area::new(1024, 7);
    area.tail(false);
    assert!(matches!(Scan::default().block(&area.blocks[0], 0, 8), Step::Fail(_)));
    // No head: nothing to replay, and not an error.
    let mut scan = Scan::default();
    assert_eq!(scan.block(&[0u8; 1024], 0, 7), Step::Stop);
    assert_eq!(scan.num_tags, 0);
}

#[test]
fn a_commit_spanning_blocks_is_padded_and_scanned_in_order() {
    let mut area = Area::new(1024, 3);
    for i in 0..12 {
        area.inode(20 + i, &file_inode(256, 0, 1));
    }
    area.tail(false);
    assert!(area.blocks.len() > 1);
    let mut scan = Scan::default();
    let last = area.blocks.len() - 1;
    for (i, b) in area.blocks.iter().enumerate() {
        // The zeroes after the tail end the area in its last block.
        let want = if i == last { Step::Stop } else { Step::Continue };
        assert_eq!(scan.block(b, i as u32, 3), want, "block {i}");
    }
    // Head, twelve inodes, the pads, the tail.
    assert_eq!(scan.num_tags as usize, 14 + area.blocks.len() - 1);
    // Out of order is corruption.
    let mut scan = Scan::default();
    assert_eq!(scan.block(&area.blocks[0], 0, 3), Step::Continue);
    assert!(matches!(scan.block(&area.blocks[1], 2, 3), Step::Fail(_)));
}

#[tokio::test]
async fn a_fast_commit_is_replayed_and_the_filesystem_checks_clean() {
    let dev = MemDevice::new(64 * MIB);
    format(&dev, &params()).await.unwrap();
    let mut fs = Filesystem::open(&dev).await.unwrap();
    let bs = fs.block_size() as u64;
    let (data, contents) = scenario(&mut fs).await;
    drop(fs);

    let report = check(&dev, &FsckOptions::repair().force(true)).await.unwrap();
    let codes: Vec<_> = report.problems.iter().map(|p| p.code).collect();
    assert_eq!(codes, ["journal-recovered"], "{:?}", report.problems);
    assert!(report.problems[0].message.contains("fast commit records"), "{:?}", report.problems);
    assert_eq!(report.exit_code(), 0);

    let fs = Filesystem::open(&dev).await.unwrap();
    assert!(!fs.superblock().feature_incompat.contains(IncompatFeatures::RECOVER));
    assert_eq!(fs.superblock().state & (state::ERROR_FS | state::FC_REPLAY), 0);
    let root = fs.read_inode(2).await.unwrap();
    assert_eq!(fs.lookup(&root, b"fcfile").await.unwrap(), Some(20));
    assert_eq!(fs.lookup(&root, b"gone").await.unwrap(), None);
    let file = fs.read_inode(20).await.unwrap();
    assert_eq!(fs.read_file(&file).await.unwrap(), contents);
    assert_eq!(file.blocks, 2 * bs / 512);
    let map = fs.read_block_bitmap(0).await.unwrap();
    let first = fs.superblock().first_data_block as u64;
    let bpg = fs.superblock().blocks_per_group as u64;
    let g = ((data - first) / bpg) as u32;
    let map = if g == 0 { map } else { fs.read_block_bitmap(g).await.unwrap() };
    let bit = |b: u64| Filesystem::<&MemDevice>::test_bit(&map, (b - first) % bpg);
    assert!(bit(data) && bit(data + 1));
    assert!(!bit(data + 2) && !bit(data + 3), "punched blocks still allocated");
    let imap = fs.read_inode_bitmap(0).await.unwrap();
    assert!(Filesystem::<&MemDevice>::test_bit(&imap, 19));
    assert!(!Filesystem::<&MemDevice>::test_bit(&imap, 20), "unlinked inode still in use");
    drop(fs);
    let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
    assert!(report.is_clean(), "{:?}", report.problems);
}

/// A replay that cannot finish leaves `ERROR_FS` and `FC_REPLAY`, as it was
/// marked before the first record, and the recovery counts as failed.
#[tokio::test]
async fn a_failed_replay_leaves_the_filesystem_marked() {
    let dev = MemDevice::new(64 * MIB);
    format(&dev, &params()).await.unwrap();
    let mut fs = Filesystem::open(&dev).await.unwrap();
    let bs = fs.block_size() as usize;
    let tid = Journal::open(&fs).await.unwrap().unwrap().header.sequence;
    let mut area = Area::new(bs, tid);
    // Unlinking a name that is not there fails ext2fs_unlink.
    area.dentry(tag::UNLINK, 2, 30, b"nothing-here");
    area.tail(false);
    install(&mut fs, &area).await;
    let mut journal = Journal::open(&fs).await.unwrap().unwrap();
    let r = crate::recovery::recover(&mut fs, &mut journal).await.unwrap();
    assert!(r.errors.iter().any(|e| e.contains("fast commit")), "{:?}", r.errors);
    fs.reload().await.unwrap();
    let st = fs.superblock().state;
    assert_eq!(st & (state::ERROR_FS | state::FC_REPLAY), state::ERROR_FS | state::FC_REPLAY);
}

/// Without `fast_commit` in the filesystem's features `e2fsck` installs no
/// replay callback: the area is not read, the log alone is replayed.
#[tokio::test]
async fn the_area_is_ignored_without_the_filesystem_feature() {
    let dev = MemDevice::new(64 * MIB);
    format(&dev, &params()).await.unwrap();
    let mut fs = Filesystem::open(&dev).await.unwrap();
    scenario(&mut fs).await;
    fs.superblock_mut().feature_compat.remove(crate::features::CompatFeatures::FAST_COMMIT);
    fs.flush_superblock().await.unwrap();
    let mut journal = Journal::open(&fs).await.unwrap().unwrap();
    let r = crate::recovery::recover(&mut fs, &mut journal).await.unwrap();
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.fast_commit_records, 0);
    let root = fs.read_inode(2).await.unwrap();
    assert_eq!(fs.lookup(&root, b"fcfile").await.unwrap(), None);
}

/// A fast-commit area that leaves the log fewer than 1024 blocks is a
/// corrupt journal superblock (`e2fsck_journal_load`).
#[tokio::test]
async fn too_large_an_area_is_refused() {
    let dev = MemDevice::new(64 * MIB);
    format(&dev, &params()).await.unwrap();
    let mut fs = Filesystem::open(&dev).await.unwrap();
    let journal = Journal::open(&fs).await.unwrap().unwrap();
    let inode = fs.read_inode(sb_ino::JOURNAL).await.unwrap();
    let first = fs.map_block(&inode, 0).await.unwrap().unwrap().physical;
    let mut sb = fs.read_block(first).await.unwrap();
    put_u32_be(&mut sb, joff::S_NUM_FC_BLKS, journal.header.maxlen - 1000);
    let incompat = journal.header.feature_incompat | jbd2_incompat::FAST_COMMIT;
    write_jsb(&fs, first, &mut sb, incompat).await;
    fs.superblock_mut().feature_incompat.insert(IncompatFeatures::RECOVER);
    fs.flush_superblock().await.unwrap();
    match Journal::open(&fs).await.unwrap() {
        Err(e) => assert!(e.0.contains("fast commit blocks"), "{e}"),
        Ok(_) => panic!("a fast commit area of all but 1000 blocks was accepted"),
    }
}

/// The differential: the same image replayed by `e2fsck -fy` and by this
/// checker, every block but the superblock's equal. Needs e2fsprogs.
#[tokio::test]
async fn a_fast_commit_replays_as_e2fsck_replays_it() {
    let have = |t: &str| std::process::Command::new(t).arg("-V").output().is_ok();
    if !have("e2fsck") {
        eprintln!("e2fsck not found: skipping the fast commit differential test");
        return;
    }
    for size in [64 * MIB, 512 * MIB] {
        let tmp = tempfile::tempdir().unwrap();
        let img = tmp.path().join("fc.img");
        {
            let dev = FileDevice::create(&img, size).await.unwrap();
            format(&dev, &params()).await.unwrap();
            let mut fs = Filesystem::open(&dev).await.unwrap();
            scenario(&mut fs).await;
            dev.flush().await.unwrap();
        }
        let theirs = tmp.path().join("theirs.img");
        let ours = tmp.path().join("ours.img");
        std::fs::copy(&img, &theirs).unwrap();
        std::fs::copy(&img, &ours).unwrap();
        let out = std::process::Command::new("e2fsck").arg("-fy").arg(&theirs).output().unwrap();
        let their_text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.code().unwrap_or(8) <= 1, "e2fsck -fy:\n{their_text}");
        let bs = {
            let dev = FileDevice::open(&ours).await.unwrap();
            let report = check(&dev, &FsckOptions::repair().force(true)).await.unwrap();
            assert!(report.exit_code() <= 1, "ours: {:?}", report.problems);
            Filesystem::open(&dev).await.unwrap().block_size() as usize
        };
        let out = std::process::Command::new("e2fsck").arg("-fn").arg(&ours).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "{size}: e2fsck -fn on our replay:\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let a = std::fs::read(&theirs).unwrap();
        let b = std::fs::read(&ours).unwrap();
        let sb_block = 1024 / bs;
        let diff: Vec<usize> = a
            .chunks(bs)
            .zip(b.chunks(bs))
            .enumerate()
            .filter(|(i, (x, y))| *i != sb_block && x != y)
            .map(|(i, _)| i)
            .collect();
        assert!(diff.is_empty(), "{size}: blocks {diff:?} differ from e2fsck's replay\n{their_text}");
    }
}
