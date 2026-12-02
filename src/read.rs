//! Synchronous, `no_std` read path.
//!
//! The rest of this crate is async, because formatting a volume wants to fan
//! out across block groups. Reading one file does not, and the consumers that
//! need it most cannot have a runtime at all: **a UEFI driver reads a kernel
//! out of a filesystem before the kernel exists** — no allocator beyond
//! `alloc`, no `async`, no `std`.
//!
//! So this module is the same on-disk structures ([`crate::structs`]) driven by
//! a synchronous seam. There is one definition of the format and two ways to
//! reach it, rather than a second reader that has to stay bit-compatible with
//! this one forever.
//!
//! It is deliberately **read-only and narrow**: mount, resolve a path, read a
//! file. No writing, no allocation policy, no journal replay. Firmware runs
//! before anything can be debugged with a shell, so what it links should be
//! small enough to read in one sitting.
//!
//! ```no_run
//! # use mkfs_ext4::read::{BlockReader, Ext4, ReadError};
//! # struct MyDev;
//! # impl BlockReader for MyDev {
//! #     fn read_at(&self, _o: u64, _b: &mut [u8]) -> Result<(), ReadError> { Ok(()) }
//! # }
//! let fs = Ext4::open(&MyDev)?;
//! let kernel = fs.read_file(&MyDev, "/vmlinuz")?;
//! # Ok::<(), mkfs_ext4::error::Error>(())
//! ```


use alloc::vec;
use alloc::vec::Vec;

use crate::error::{Error, Result};
use crate::features::IncompatFeatures;
use crate::structs::dirent;
use crate::structs::extent::{Extent, ExtentHeader, ExtentIdx};
use crate::structs::inode::Inode;
use crate::structs::superblock::{Superblock, SUPERBLOCK_OFFSET};
use crate::structs::GroupDesc;

/// The root directory is always inode 2 in ext2/3/4.
pub const ROOT_INO: u32 = 2;

/// A synchronous byte-range reader.
///
/// The caller owns the device. A UEFI consumer wraps `BlockIO`, a host test
/// wraps a `Vec<u8>`, and neither needs a runtime.
pub trait BlockReader {
    /// Fill `buf` from `offset`.
    ///
    /// On failure, hand back what the device said. [`Ext4`] folds it, with
    /// the offset, into [`Error::DeviceRead`].
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> core::result::Result<(), ReadError>;
}

/// Why a [`BlockReader`] could not fill a buffer.
///
/// Firmware has exactly one fact to report — the device's own status word,
/// an `EFI_STATUS`, an errno, a pallet mapping failure — and it is carried as
/// the opaque number it is, so the `no_std` core stays free of any platform's
/// error type. A reader with nothing to say uses [`ReadError::default`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReadError {
    /// The device's status as it reported it; zero when it gave none.
    pub status: u64,
}

impl ReadError {
    /// A failure carrying the device's status word.
    pub const fn new(status: u64) -> Self {
        Self { status }
    }
}

impl core::fmt::Display for ReadError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.status == 0 {
            f.write_str("device read failed")
        } else {
            write!(f, "device read failed, status {:#x}", self.status)
        }
    }
}

impl From<ReadError> for Error {
    /// Without an offset: [`read_exact`] supplies one, and this is for a
    /// reader that fails before it has one to give.
    fn from(e: ReadError) -> Self {
        Error::DeviceRead {
            offset: 0,
            status: e.status,
        }
    }
}

fn read_exact(dev: &impl BlockReader, offset: u64, buf: &mut [u8]) -> Result<()> {
    dev.read_at(offset, buf).map_err(|e| Error::DeviceRead {
        offset,
        status: e.status,
    })
}

/// A mounted filesystem: the superblock, plus enough geometry to find inodes.
#[derive(Debug, Clone)]
pub struct Ext4 {
    /// The superblock as read from disk.
    pub sb: Superblock,
    block_size: u64,
    inode_size: u64,
    inodes_per_group: u32,
    desc_size: u64,
    desc_per_block: u32,
}

impl Ext4 {
    /// Read the superblock and derive the geometry needed to resolve inodes.
    pub fn open(dev: &impl BlockReader) -> Result<Ext4> {
        let mut buf = [0u8; 1024];
        read_exact(dev, SUPERBLOCK_OFFSET, &mut buf)?;
        let sb = Superblock::decode(&buf)?;
        // The geometry `Filesystem::open` checks too (#41): nothing below is
        // computable from a corrupt shift or size.
        sb.check_geometry(None)?;

        let block_size = 1024u64 << sb.log_block_size;
        let inode_size = sb.inode_size as u64;
        // 32 bytes without `64bit` whatever `s_desc_size` says, as the
        // kernel and `Filesystem` read it.
        let desc_size = sb.desc_size() as u64;
        let desc_per_block = sb.desc_per_block();

        if block_size == 0 || inode_size == 0 || sb.inodes_per_group == 0 {
            return Err(Error::corrupt("ext4 read", "superblock geometry is zero"));
        }

        // A `BlockReader` does not know its size, so the bound
        // `Filesystem::open` puts on the descriptor table (it must fit the
        // device) is checked by reading the table's last block, as
        // `ext2fs_open2` finds out by reading the whole table (#41, #49). A
        // table past the end of the device is then an error at open, not an
        // inode lookup that fails later for some groups and not others.
        // Under meta_bg that is two reads: the last block of the classic
        // table, and the last distributed block, in the last meta block
        // group (#44).
        let table_blocks = sb.gdt_blocks();
        let mut last = vec![0u8; block_size as usize];
        let classic_blocks = if sb.desc_block_is_distributed(0) {
            0
        } else if sb.feature_incompat.contains(IncompatFeatures::META_BG) {
            sb.first_meta_bg.min(table_blocks)
        } else {
            table_blocks
        };
        let classic = classic_blocks.checked_sub(1);
        let distributed = table_blocks
            .checked_sub(1)
            .filter(|&b| sb.desc_block_is_distributed(b));
        for b in classic.into_iter().chain(distributed) {
            read_exact(dev, sb.descriptor_block_loc(b) * block_size, &mut last)?;
        }

        let inodes_per_group = sb.inodes_per_group;
        Ok(Ext4 {
            sb,
            block_size,
            inode_size,
            inodes_per_group,
            desc_size,
            desc_per_block,
        })
    }

    /// Filesystem block size in bytes.
    pub fn block_size(&self) -> u64 {
        self.block_size
    }

    /// Group `group`'s descriptor, from the descriptor block that holds it:
    /// the classic table, or under meta_bg the block in its own meta block
    /// group (#44, findings `6224225bbf29`, `efc124177580`).
    fn read_group_desc(&self, dev: &impl BlockReader, group: u32) -> Result<GroupDesc> {
        let block = self.sb.descriptor_block_loc(group / self.desc_per_block);
        let within = (group % self.desc_per_block) as u64;
        let off = block * self.block_size + within * self.desc_size;
        let mut buf = vec![0u8; self.desc_size as usize];
        read_exact(dev, off, &mut buf)?;
        Ok(GroupDesc::decode(&buf, self.desc_size as usize))
    }

    /// Read one inode by number.
    pub fn read_inode(&self, dev: &impl BlockReader, ino: u32) -> Result<Inode> {
        // `ext2fs_read_inode`: EXT2_ET_BAD_INODE_NUM past `s_inodes_count`,
        // as `Filesystem::inode_location` refuses it.
        if ino == 0 || ino > self.sb.inodes_count {
            return Err(Error::corrupt("ext4 read", "inode number out of range"));
        }
        let group = (ino - 1) / self.inodes_per_group;
        if group >= self.sb.group_count() {
            return Err(Error::corrupt("ext4 read", "inode number out of range"));
        }
        let index = ((ino - 1) % self.inodes_per_group) as u64;
        let gd = self.read_group_desc(dev, group)?;
        let table = gd.inode_table * self.block_size;
        let off = table + index * self.inode_size;

        let mut buf = vec![0u8; self.inode_size as usize];
        read_exact(dev, off, &mut buf)?;
        Inode::decode(&buf, self.inode_size as usize)
    }

    /// Walk an inode's extent tree and return its extents in logical order.
    ///
    /// Only the extent form is supported: a filesystem this crate wrote always
    /// uses extents, and firmware reading a legacy indirect-mapped image is not
    /// a case worth carrying.
    fn extents_of(&self, dev: &impl BlockReader, inode: &Inode) -> Result<Vec<Extent>> {
        if !inode.uses_extents() {
            return Err(Error::UnsupportedFeature(
                alloc::string::String::from("inode uses the legacy indirect block map, not extents"),
            ));
        }
        let mut out = Vec::new();
        self.walk_extents(dev, &inode.block, &mut out, None)?;
        out.sort_by_key(|e| e.block);
        Ok(out)
    }

    fn walk_extents(
        &self,
        dev: &impl BlockReader,
        node: &[u8],
        out: &mut Vec<Extent>,
        want: Option<u16>,
    ) -> Result<()> {
        // `ExtentHeader::decode` validates the magic itself.
        let hdr = ExtentHeader::decode(node)?;
        // A malformed tree must not become unbounded recursion in firmware:
        // the root at most EXT4_MAX_EXTENT_DEPTH deep, and each child exactly
        // one level below its parent, as `Filesystem` walks it.
        match want {
            None if hdr.depth > crate::structs::extent::MAX_DEPTH => {
                return Err(Error::corrupt("ext4 read", "extent tree deeper than 5 levels"));
            }
            Some(want) if hdr.depth != want => {
                return Err(Error::corrupt("ext4 read", "extent node at the wrong depth"));
            }
            _ => {}
        }

        let entries = hdr.entries as usize;
        if hdr.depth == 0 {
            for i in 0..entries {
                let at = 12 + i * 12;
                if at + 12 > node.len() {
                    return Err(Error::corrupt("ext4 read", "extent runs past its node"));
                }
                out.push(Extent::decode(&node[at..at + 12]));
            }
            return Ok(());
        }

        for i in 0..entries {
            let at = 12 + i * 12;
            if at + 12 > node.len() {
                return Err(Error::corrupt("ext4 read", "extent index runs past its node"));
            }
            let idx = ExtentIdx::decode(&node[at..at + 12]);
            let mut child = vec![0u8; self.block_size as usize];
            read_exact(dev, idx.leaf * self.block_size, &mut child)?;
            self.walk_extents(dev, &child, out, Some(hdr.depth - 1))?;
        }
        Ok(())
    }

    /// Read a whole file by inode.
    pub fn read_inode_data(&self, dev: &impl BlockReader, inode: &Inode) -> Result<Vec<u8>> {
        let size = inode.size;
        // A corrupt or very large `i_size` is an error, not an allocation
        // failure that aborts the firmware.
        let len = usize::try_from(size)
            .map_err(|_| Error::corrupt("ext4 read", "file larger than memory"))?;
        let mut out = Vec::new();
        out.try_reserve_exact(len)
            .map_err(|_| Error::corrupt("ext4 read", "file larger than memory"))?;
        out.resize(len, 0);
        for e in self.extents_of(dev, inode)? {
            let start = e.block as u64 * self.block_size;
            if start >= size {
                continue;
            }
            // An uninitialised extent reads as zeroes rather than as whatever
            // the allocator left behind.
            if e.is_uninit() {
                continue;
            }
            let len = (e.effective_len() as u64 * self.block_size).min(size - start);
            read_exact(
                dev,
                e.start * self.block_size,
                &mut out[start as usize..(start + len) as usize],
            )?;
        }
        Ok(out)
    }

    /// List one directory's entries as `(name, inode)`.
    ///
    /// Each block is walked by [`dirent::parse_block`], the parser
    /// `Filesystem::read_dir` uses: an entry's `rec_len` must stay inside its
    /// block and its name inside its `rec_len` (`ext4_check_dir_entry`). A
    /// name running into the next record used to be read with that record's
    /// bytes as part of it (finding `e829f511800a`); a malformed entry now
    /// fails the read as corruption rather than resolving a name that is not
    /// there.
    ///
    /// Only the blocks the directory maps inside `i_size` are read, as
    /// `ext2fs_dir_iterate` visits them: a hole or an unwritten extent holds
    /// no entries (`Filesystem::read_dir` skips them too).
    pub fn read_dir(&self, dev: &impl BlockReader, dir: &Inode) -> Result<Vec<(Vec<u8>, u32)>> {
        let blocks_in_size = dir.size.div_ceil(self.block_size);
        let mut out = Vec::new();
        let mut block = vec![0u8; self.block_size as usize];
        for e in self.extents_of(dev, dir)? {
            if e.is_uninit() {
                continue;
            }
            for k in 0..e.effective_len() as u64 {
                if e.block as u64 + k >= blocks_in_size {
                    break;
                }
                read_exact(dev, (e.start + k) * self.block_size, &mut block)?;
                for entry in dirent::parse_block(&block)? {
                    // The checksum tail (inode 0) is not a name.
                    if entry.inode != 0 && !entry.name.is_empty() {
                        out.push((entry.name, entry.inode));
                    }
                }
            }
        }
        Ok(out)
    }

    /// Resolve an absolute path to its inode number.
    ///
    /// Plain component-by-component descent: no symlink following, no `..`
    /// handling. Firmware reads a known layout, and quietly resolving a symlink
    /// out of an image it is about to boot is not a favour.
    pub fn lookup(&self, dev: &impl BlockReader, path: &str) -> Result<u32> {
        let mut ino = ROOT_INO;
        for part in path.split('/').filter(|p| !p.is_empty() && *p != ".") {
            let dir = self.read_inode(dev, ino)?;
            let entries = self.read_dir(dev, &dir)?;
            let found = entries
                .iter()
                .find(|(name, _)| name.as_slice() == part.as_bytes())
                .map(|(_, i)| *i);
            match found {
                Some(next) => ino = next,
                None => return Err(Error::corrupt("ext4 read", "path component not found")),
            }
        }
        Ok(ino)
    }

    /// Read a file by absolute path — the call firmware actually makes.
    pub fn read_file(&self, dev: &impl BlockReader, path: &str) -> Result<Vec<u8>> {
        let ino = self.lookup(dev, path)?;
        let inode = self.read_inode(dev, ino)?;
        self.read_inode_data(dev, &inode)
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::device::{BlockDevice, MemDevice};
    use crate::params::Params;

    /// Adapts the async device to the synchronous seam, so the reader is
    /// exercised against a filesystem *this crate wrote*. If the formatter and
    /// the reader ever disagree about the on-disk layout, this is where it
    /// shows — which is the whole reason the two share `structs`.
    struct SyncOver<'a>(&'a MemDevice);

    impl BlockReader for SyncOver<'_> {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> core::result::Result<(), ReadError> {
            futures::executor::block_on(self.0.read_at(offset, buf))
                .map_err(|_| ReadError::default())
        }
    }

    /// The status a reader hands back reaches the caller, with the offset
    /// the reader was asked for — the two facts a firmware log can print.
    #[test]
    fn a_readers_status_word_reaches_the_error() {
        struct Refuses;
        impl BlockReader for Refuses {
            fn read_at(&self, _: u64, _: &mut [u8]) -> core::result::Result<(), ReadError> {
                Err(ReadError::new(0x8000_0000_0000_0007)) // EFI_DEVICE_ERROR
            }
        }
        let err = Ext4::open(&Refuses).unwrap_err();
        assert!(
            matches!(
                err,
                Error::DeviceRead {
                    offset: 1024,
                    status: 0x8000_0000_0000_0007
                }
            ),
            "{err:?}"
        );
        assert_eq!(
            err.to_string(),
            "device read failed at offset 1024, device status 0x8000000000000007"
        );
    }

    async fn formatted(size: u64, block_size: Option<u32>) -> MemDevice {
        let dev = MemDevice::new(size);
        let params = Params {
            block_size,
            ..Params::default()
        };
        crate::format::format(&dev, &params).await.unwrap();
        dev
    }

    #[tokio::test]
    async fn reads_back_the_superblock_this_crate_wrote() {
        for (size, bs) in [(64 << 20, Some(4096)), (16 << 20, Some(1024))] {
            let dev = formatted(size, bs).await;
            let fs = Ext4::open(&SyncOver(&dev)).expect("superblock decodes");
            assert_eq!(
                fs.block_size(),
                bs.unwrap() as u64,
                "block size disagrees for a {size}-byte device"
            );
            assert!(fs.sb.inodes_per_group > 0);
        }
    }

    #[tokio::test]
    async fn walks_the_root_directory() {
        let dev = formatted(64 << 20, Some(4096)).await;
        let d = SyncOver(&dev);
        let fs = Ext4::open(&d).unwrap();

        let root = fs.read_inode(&d, ROOT_INO).expect("root inode");
        assert!(root.is_dir(), "inode 2 must be a directory");

        let entries = fs.read_dir(&d, &root).expect("root dirents");
        let names: Vec<&[u8]> = entries.iter().map(|(n, _)| n.as_slice()).collect();
        assert!(names.contains(&b".".as_slice()), "root is missing '.'");
        assert!(names.contains(&b"..".as_slice()), "root is missing '..'");

        // `.` points back at the root, which is the cheapest check that the
        // dirent decode is aligned rather than merely plausible.
        let dot = entries.iter().find(|(n, _)| n == b".").unwrap().1;
        assert_eq!(dot, ROOT_INO);
    }

    #[tokio::test]
    async fn lookup_resolves_the_root_and_refuses_what_is_not_there() {
        let dev = formatted(64 << 20, Some(4096)).await;
        let d = SyncOver(&dev);
        let fs = Ext4::open(&d).unwrap();

        assert_eq!(fs.lookup(&d, "/").unwrap(), ROOT_INO);
        assert_eq!(fs.lookup(&d, "").unwrap(), ROOT_INO);
        assert!(fs.lookup(&d, "/nothing-here").is_err());
    }

    /// Finding `e829f511800a` (#48): a name longer than its own record is
    /// corruption, not a name made of the next record's bytes. The root's
    /// `..` (rec_len 12) is given a name_len reaching into `lost+found`'s
    /// entry; the sync reader then refuses the directory, as `Filesystem`
    /// does, instead of listing a `..` that is not on disk.
    #[tokio::test]
    async fn a_name_past_its_record_is_corruption() {
        let dev = formatted(64 << 20, Some(4096)).await;
        let d = SyncOver(&dev);
        let fs = Ext4::open(&d).unwrap();
        let root = fs.read_inode(&d, ROOT_INO).unwrap();
        assert!(fs.lookup(&d, "/lost+found").is_ok());

        let block = fs.extents_of(&d, &root).unwrap()[0].start * fs.block_size();
        let mut head = vec![0u8; 4096];
        dev.read_at(block, &mut head).await.unwrap();
        // "." at 0 (rec_len 12), ".." at 12 (rec_len 12), lost+found at 24.
        assert_eq!(&head[12 + 8..12 + 10], b"..");
        assert_eq!(u16::from_le_bytes([head[16], head[17]]), 12);
        head[12 + 6] = 12; // name_len 12 > rec_len 12 - 8
        dev.write_at(block, &head).await.unwrap();

        assert!(
            matches!(fs.read_dir(&d, &root), Err(Error::Corrupt { .. })),
            "a name overflowing its rec_len was accepted"
        );
        assert!(fs.lookup(&d, "/lost+found").is_err());

        // The async reader gives the same verdict on the same bytes.
        let afs = crate::fs::Filesystem::open(&dev).await.unwrap();
        let aroot = afs.read_inode(ROOT_INO).await.unwrap();
        assert!(afs.read_dir(&aroot).await.is_err());
    }

    #[tokio::test]
    async fn refuses_a_device_that_is_not_ext4() {
        let dev = MemDevice::new(16 << 20);
        assert!(
            Ext4::open(&SyncOver(&dev)).is_err(),
            "a zeroed device must not decode as a filesystem"
        );
    }

    // ---- #44 (findings 6224225bbf29, efc124177580): descriptors under
    // meta_bg live in their own meta block group, not in the classic table.

    const MIB: u64 = 1 << 20;

    /// 1 KiB blocks so a few hundred MiB already spans several meta block
    /// groups, as `fs::tests::small_groups` does.
    async fn small_groups(features: &str, first_meta_bg: Option<u32>, size: u64) -> MemDevice {
        let dev = MemDevice::new(size);
        let mut params = Params::new(crate::params::Profile::Ext4)
            .block_size(1024)
            .no_journal()
            .features(features)
            .uuid(*b"0123456789abcdef")
            .mkfs_time(1_700_000_000);
        params.first_meta_bg = first_meta_bg;
        crate::format::format(&dev, &params).await.unwrap();
        dev
    }

    /// Every group's descriptor read by the sync path is the one `Filesystem`
    /// reads, and an inode in a group past the first meta block group (its
    /// descriptor in a distributed block) reads back as written.
    #[tokio::test]
    async fn an_inode_past_the_first_meta_group_reads_back_under_meta_bg() {
        let cases: [(&str, &str, Option<u32>); 3] = [
            ("classic", "^meta_bg", None),
            ("meta_bg", "meta_bg", None),
            ("meta_bg, first_meta_bg 1", "meta_bg", Some(1)),
        ];
        for (name, features, first_meta_bg) in cases {
            let dev = small_groups(features, first_meta_bg, 512 * MIB).await;
            let fs = crate::fs::Filesystem::open(&dev).await.unwrap();
            let dpb = fs.superblock().desc_per_block();
            let groups = fs.superblock().group_count();
            assert!(groups >= 3 * dpb, "{name}: three meta block groups at least");

            // Mark an inode in a group of the third meta block group.
            let group = 2 * dpb + 3;
            let ino = group * fs.superblock().inodes_per_group + 1;
            let mut inode = fs.read_inode(ino).await.unwrap();
            inode.mode = 0o100644;
            inode.size = 0x1234_5678;
            inode.links_count = 7;
            fs.write_inode(ino, &inode).await.unwrap();
            let descs: Vec<GroupDesc> = fs.group_descs().to_vec();
            drop(fs);

            let d = SyncOver(&dev);
            let sync = Ext4::open(&d).unwrap_or_else(|e| panic!("{name}: open: {e}"));
            for g in 0..groups {
                let gd = sync.read_group_desc(&d, g).unwrap();
                assert_eq!(gd.inode_table, descs[g as usize].inode_table, "{name}: group {g}");
                assert_eq!(gd.block_bitmap, descs[g as usize].block_bitmap, "{name}: group {g}");
            }
            let back = sync.read_inode(&d, ino).unwrap();
            assert_eq!(
                (back.mode, back.size, back.links_count),
                (0o100644, 0x1234_5678, 7),
                "{name}: inode {ino} in group {group}"
            );
            // And the root, in group 0, still resolves.
            assert!(sync.read_inode(&d, ROOT_INO).unwrap().is_dir(), "{name}");
        }
    }

    /// The device seen as if it ended at `len`: reads past it fail.
    struct Truncated<'a>(&'a MemDevice, u64);

    impl BlockReader for Truncated<'_> {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> core::result::Result<(), ReadError> {
            if offset + buf.len() as u64 > self.1 {
                return Err(ReadError::new(1));
            }
            SyncOver(self.0).read_at(offset, buf)
        }
    }

    /// A meta_bg image cut short: its classic area (nothing, at first_meta_bg
    /// 0) is all there, but the last meta block group's descriptor block is
    /// not, and open says so rather than mounting a table it cannot read.
    #[tokio::test]
    async fn a_truncated_meta_bg_table_is_refused_at_open() {
        let dev = small_groups("meta_bg", None, 512 * MIB).await;
        assert!(Ext4::open(&Truncated(&dev, 512 * MIB)).is_ok(), "the whole image opens");
        let err = Ext4::open(&Truncated(&dev, 256 * MIB)).unwrap_err();
        assert!(
            matches!(err, Error::DeviceRead { offset, .. } if offset >= 256 * MIB),
            "a table whose last block is past the end must be refused: {err:?}"
        );
    }
}
