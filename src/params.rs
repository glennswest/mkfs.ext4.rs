//! Formatting parameters, and the defaults `mke2fs` applies.
//!
//! The defaults come from `misc/mke2fs.conf.in` and the size classification in
//! `parse_fs_type()` in `misc/mke2fs.c`. Reproducing them exactly is the point:
//! a 64 MiB ext4 filesystem gets 1 KiB blocks and one inode per 4 KiB, not the
//! 4 KiB blocks a reading of the defaults section alone would suggest.

#[cfg(not(feature = "std"))]
use alloc::{string::String};

use crate::features::{CompatFeatures, FeatureMasks, IncompatFeatures, RoCompatFeatures};

/// Which filesystem to write.
///
/// `mke2fs` is one program that writes all three; the profile only decides
/// which features are turned on over the common base.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Profile {
    /// No journal, no extents.
    Ext2,
    /// A journal, but no extents.
    Ext3,
    /// Journal, extents, checksums, 64-bit.
    #[default]
    Ext4,
}

impl Profile {
    /// The name `mke2fs -t` uses.
    pub fn name(&self) -> &'static str {
        match self {
            Profile::Ext2 => "ext2",
            Profile::Ext3 => "ext3",
            Profile::Ext4 => "ext4",
        }
    }

    /// Features this profile adds over `base_features`.
    ///
    /// From the `[fs_types]` section of `mke2fs.conf`.
    pub fn features(&self) -> FeatureMasks {
        let mut m = base_features();
        match self {
            Profile::Ext2 => {}
            Profile::Ext3 => {
                m.compat |= CompatFeatures::HAS_JOURNAL;
            }
            Profile::Ext4 => {
                m.compat |= CompatFeatures::HAS_JOURNAL | CompatFeatures::ORPHAN_FILE;
                m.incompat |= IncompatFeatures::EXTENTS
                    | IncompatFeatures::FLEX_BG
                    | IncompatFeatures::SIXTY_FOUR_BIT
                    | IncompatFeatures::CSUM_SEED;
                m.ro_compat |= RoCompatFeatures::HUGE_FILE
                    | RoCompatFeatures::METADATA_CSUM
                    | RoCompatFeatures::DIR_NLINK
                    | RoCompatFeatures::EXTRA_ISIZE;
            }
        }
        m
    }
}

impl core::str::FromStr for Profile {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ext2" => Ok(Profile::Ext2),
            "ext3" => Ok(Profile::Ext3),
            "ext4" => Ok(Profile::Ext4),
            other => Err(format!("unknown filesystem type '{other}'")),
        }
    }
}

/// `base_features` from `mke2fs.conf`: the features every profile starts with.
pub fn base_features() -> FeatureMasks {
    FeatureMasks {
        compat: CompatFeatures::RESIZE_INODE
            | CompatFeatures::DIR_INDEX
            | CompatFeatures::EXT_ATTR,
        incompat: IncompatFeatures::FILETYPE,
        ro_compat: RoCompatFeatures::SPARSE_SUPER | RoCompatFeatures::LARGE_FILE,
    }
}

/// The size class `mke2fs` puts a filesystem in, which chooses the block size
/// and inode ratio. `parse_fs_type()` in `misc/mke2fs.c`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeType {
    /// Under 3 MiB.
    Floppy,
    /// Under 512 MiB.
    Small,
    /// Under 4 TiB.
    Default,
    /// Under 16 TiB.
    Big,
    /// 16 TiB and up.
    Huge,
}

impl SizeType {
    /// Classify by total size in bytes.
    ///
    /// `mke2fs` compares block counts against a block count for one megabyte,
    /// which is the same comparison in bytes and so does not depend on the
    /// block size it has not chosen yet.
    pub fn of(size_bytes: u64) -> Self {
        const MIB: u64 = 1024 * 1024;
        match size_bytes {
            s if s < 3 * MIB => SizeType::Floppy,
            s if s < 512 * MIB => SizeType::Small,
            s if s < 4 * 1024 * 1024 * MIB => SizeType::Default,
            s if s < 16 * 1024 * 1024 * MIB => SizeType::Big,
            _ => SizeType::Huge,
        }
    }

    /// Default block size for this class.
    pub fn block_size(&self) -> u32 {
        match self {
            SizeType::Floppy | SizeType::Small => 1024,
            _ => 4096,
        }
    }

    /// The `[fs_types]` name `mke2fs.conf` gives this class.
    pub fn name(&self) -> &'static str {
        match self {
            SizeType::Floppy => "floppy",
            SizeType::Small => "small",
            SizeType::Default => "default",
            SizeType::Big => "big",
            SizeType::Huge => "huge",
        }
    }

    /// Default bytes-per-inode for this class.
    pub fn inode_ratio(&self) -> u32 {
        match self {
            SizeType::Floppy => 8192,
            SizeType::Small => 4096,
            SizeType::Default => 16384,
            SizeType::Big => 32768,
            SizeType::Huge => 65536,
        }
    }
}

/// What `mke2fs.conf.in` sets for one `[fs_types]` usage type: block size,
/// inode ratio, inode size, each `None` where the type leaves it to
/// `[defaults]`. `largefile`'s `blocksize = -1` is the page size, 4096.
fn usage_type(name: &str) -> Option<(Option<u32>, Option<u32>, Option<u16>)> {
    Some(match name {
        "small" => (Some(1024), Some(4096), None),
        "floppy" => (Some(1024), Some(8192), None),
        "big" => (None, Some(32768), None),
        "huge" => (None, Some(65536), None),
        "news" => (None, Some(4096), None),
        "largefile" => (Some(4096), Some(1_048_576), None),
        "largefile4" => (Some(4096), Some(4_194_304), None),
        "hurd" => (Some(4096), None, Some(128)),
        _ => return None,
    })
}

/// Whether `mke2fs.conf.in` defines this usage type (`-T`).
pub fn is_usage_type(name: &str) -> bool {
    name == "default" || usage_type(name).is_some()
}

/// The block size, inode ratio and inode size `mke2fs` takes from its profile
/// for a filesystem of this class, or of these `-T` usage types
/// (`parse_fs_type`, then `get_int_from_profile`: the last type that sets a
/// value wins, `[defaults]` otherwise: 4096, 16384, 256).
pub fn profile_defaults(class: SizeType, usage_types: Option<&str>) -> (u32, u32, u16) {
    let (mut bs, mut ratio, mut isize) = (4096, 16384, 256);
    let list = usage_types.unwrap_or(class.name());
    for name in list.split(',') {
        if let Some((b, r, i)) = usage_type(name) {
            bs = b.unwrap_or(bs);
            ratio = r.unwrap_or(ratio);
            isize = i.unwrap_or(isize);
        }
    }
    (bs, ratio, isize)
}

/// `mke2fs` default for `default_mntopts`: `acl,user_xattr`.
pub const DEFAULT_MNTOPTS: u32 =
    crate::structs::superblock::defm::ACL | crate::structs::superblock::defm::XATTR_USER;

/// How large a journal to create.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JournalSize {
    /// The size `mke2fs` picks for the filesystem's block count.
    #[default]
    Default,
    /// An explicit number of blocks.
    Blocks(u32),
    /// An explicit size in MiB, as `mke2fs -J size=N` takes it: converted to
    /// blocks of the chosen block size (`jsize_to_blks`).
    Megabytes(u32),
    /// No journal, whatever the profile says.
    None,
}

/// Everything needed to lay down a filesystem.
///
/// Fields left `None` take the `mke2fs` default for the device size, which is
/// computed in [`crate::layout::Geometry::compute`] rather than here — the
/// defaults depend on the size, and the size is not known until the device is.
#[derive(Debug, Clone)]
pub struct Params {
    /// Which filesystem to write.
    pub profile: Profile,
    /// Block size in bytes. `mke2fs -b`.
    pub block_size: Option<u32>,
    /// The device's logical sector size, which sets the floor for the block
    /// size. Taken from the device when not given.
    pub sector_size: Option<u32>,
    /// Inode size in bytes. `mke2fs -I`.
    pub inode_size: Option<u16>,
    /// Total inodes. `mke2fs -N`.
    pub inodes_count: Option<u32>,
    /// Bytes per inode. `mke2fs -i`.
    pub inode_ratio: Option<u32>,
    /// Percentage of blocks reserved for root. `mke2fs -m`.
    pub reserved_percent: f64,
    /// Volume label. `mke2fs -L`.
    pub label: Option<String>,
    /// Filesystem UUID. `mke2fs -U`. Random when absent.
    pub uuid: Option<[u8; 16]>,
    /// Directory hash seed. `mke2fs -E hash_seed=`. Random when absent.
    pub hash_seed: Option<[u8; 16]>,
    /// Blocks per group. `mke2fs -g`. Under `bigalloc` this is clusters
    /// per group, as `mke2fs -g` reads it there.
    pub blocks_per_group: Option<u32>,
    /// Cluster size in bytes, under `-O bigalloc`. `mke2fs -C`. A power of
    /// two from the block size to 512 MiB; `None` is 16 blocks, as
    /// `mke2fs.conf`'s absent `cluster_size` makes it. Refused without
    /// `bigalloc`, as `mke2fs` refuses it (#12).
    pub cluster_size: Option<u32>,
    /// Groups per flex group, as a count not a log. `mke2fs -G`.
    pub flex_bg_size: Option<u32>,
    /// First meta block group. `mke2fs -E first_meta_bg=`.
    pub first_meta_bg: Option<u32>,
    /// Seconds between multiple-mount-protection heartbeats.
    /// `mke2fs -E mmp_update_interval=`.
    pub mmp_update_interval: Option<u16>,
    /// Journal sizing. `mke2fs -J size=`.
    pub journal: JournalSize,
    /// Feature overrides applied after the profile's own. `mke2fs -O`.
    pub feature_spec: Option<String>,
    /// Creation timestamp. Fixed rather than "now" makes output reproducible,
    /// the same role `SOURCE_DATE_EPOCH` plays for `mke2fs`.
    pub mkfs_time: Option<u64>,
    /// Write only the part of each inode table in use, leaving the rest for
    /// the kernel to zero.
    ///
    /// `mke2fs -E lazy_itable_init`. Enormously faster on a large device.
    /// The unwritten tail is described by `bg_itable_unused` and INODE_UNINIT,
    /// which only a group descriptor checksum (`metadata_csum` or
    /// `uninit_bg`) makes trustworthy; without one, as in `mke2fs`, the part
    /// in use is the whole table and every table is still zeroed (#45).
    pub lazy_itable_init: bool,
    /// The device already reads back as zeros everywhere.
    ///
    /// Then the inode tables and the body of the journal need not be written:
    /// they are already what they must be. The filesystem produced is
    /// **byte-identical** to the one produced without this — the difference is
    /// only in how much was written to get there, which on a 1 TiB volume is
    /// about 17 GiB against about 1 GiB.
    ///
    /// True of a freshly created sparse file, of a thin volume that has never
    /// been written, and of a device just discarded. **Not** true of a device
    /// with anything on it: the inode tables would be marked zeroed while
    /// holding whatever was there before, and a stale block in the journal
    /// range with a plausible magic would be replayed as a transaction.
    pub zeroed_medium: bool,
    /// Reserved-block owner. `mke2fs -E resuid=`.
    pub resuid: u16,
    /// Reserved-block group. `mke2fs -E resgid=`.
    pub resgid: u16,
    /// Bound on how many block groups are written at once. `None` uses twice
    /// the available parallelism, capped at 64; zero is taken as one. Each
    /// group in flight holds its two bitmaps, so this also bounds a format's
    /// memory.
    pub concurrency: Option<usize>,
    /// The e2fsprogs release whose `mke2fs` output to reproduce where
    /// releases differ (#28). The newest by default.
    pub e2fsprogs: E2fsprogs,
    /// `mke2fs -T`: usage types from `mke2fs.conf`'s `[fs_types]`, comma
    /// separated (`news`, `largefile`, `small`, ...). They replace the size
    /// class, as `parse_fs_type` does, and the last one to set a value wins.
    /// A name `mke2fs.conf` does not define is passed over (`mke2fs` warns).
    pub usage_types: Option<String>,
}

/// An e2fsprogs release this formatter reproduces, where its `mke2fs`
/// output differs from the others'.
///
/// Every release writes the same filesystem but for what is listed at each
/// variant. A differential test asks the host's `mke2fs -V`
/// ([`E2fsprogs::parse`]) and formats for that release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[non_exhaustive]
pub enum E2fsprogs {
    /// 1.47.3 (2025-07-08), the release the golden images were made with,
    /// and the same output as every 1.47 before it.
    V1_47_3,
    /// 1.47.4 (2026-03-06). `ext2fs_default_orphan_file_blocks` sizes the
    /// orphan file by the block size: `blocks / block_size` from 128Ki
    /// blocks, and past 2Mi blocks `EXT4_DEFAULT_ORPHAN_FILE_SIZE /
    /// blocksize`, which the unparenthesised `#define ... 2 << 20` makes
    /// `2 << (20 / blocksize)`: two blocks.
    #[default]
    V1_47_4,
}

impl E2fsprogs {
    /// The release a version line names, as `mke2fs -V` or `e2fsck -V`
    /// prints it (`mke2fs 1.47.3 (8-Jul-2025)`): the newest release here not
    /// after it, so a 1.47.2 reads as 1.47.3 (they write the same) and a
    /// 1.47.5 as 1.47.4. `None` without a version, or before 1.47.
    pub fn parse(line: &str) -> Option<Self> {
        let version = line.split_whitespace().find_map(|w| {
            let mut parts = w.split('.').map(|p| p.parse::<u32>().ok());
            let major = parts.next()??;
            let minor = parts.next()??;
            let patch = parts.next().unwrap_or(Some(0))?;
            parts.next().is_none().then_some((major, minor, patch))
        })?;
        if version < (1, 47, 0) {
            None
        } else if version < (1, 47, 4) {
            Some(Self::V1_47_3)
        } else {
            Some(Self::V1_47_4)
        }
    }
}

impl Default for Params {
    fn default() -> Self {
        Self {
            profile: Profile::Ext4,
            block_size: None,
            sector_size: None,
            inode_size: None,
            inodes_count: None,
            inode_ratio: None,
            reserved_percent: 5.0,
            label: None,
            uuid: None,
            hash_seed: None,
            blocks_per_group: None,
            cluster_size: None,
            flex_bg_size: None,
            first_meta_bg: None,
            mmp_update_interval: None,
            journal: JournalSize::Default,
            feature_spec: None,
            mkfs_time: None,
            lazy_itable_init: false,
            zeroed_medium: false,
            resuid: 0,
            resgid: 0,
            concurrency: None,
            e2fsprogs: E2fsprogs::default(),
            usage_types: None,
        }
    }
}

impl Params {
    /// Parameters for a profile, with every `mke2fs` default in place.
    pub fn new(profile: Profile) -> Self {
        Self {
            profile,
            ..Default::default()
        }
    }

    /// Set the volume label. Truncated to 16 bytes, as `mke2fs` does.
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Set the filesystem UUID.
    pub fn uuid(mut self, uuid: [u8; 16]) -> Self {
        self.uuid = Some(uuid);
        self
    }

    /// Set the block size.
    pub fn block_size(mut self, size: u32) -> Self {
        self.block_size = Some(size);
        self
    }

    /// Declare the device's logical sector size.
    ///
    /// The block size can never be smaller than this: a filesystem laid out in
    /// 1 KiB blocks on a device that only accepts 4 KiB writes cannot be
    /// written a block at a time.
    ///
    /// This is a floor on top of the device's own
    /// [`logical_sector_size`](crate::device::BlockDevice::logical_sector_size):
    /// `format` takes the larger of the two, so it can raise the sector (an
    /// image in a file for a 4 KiB drive) but never lower it.
    pub fn sector_size(mut self, size: u32) -> Self {
        self.sector_size = Some(size);
        self
    }

    /// Reproduce this e2fsprogs release's `mke2fs` where releases differ.
    pub fn e2fsprogs(mut self, release: E2fsprogs) -> Self {
        self.e2fsprogs = release;
        self
    }

    /// Set the cluster size, for a `bigalloc` filesystem (`mke2fs -C`).
    pub fn cluster_size(mut self, size: u32) -> Self {
        self.cluster_size = Some(size);
        self
    }

    /// Set the inode size.
    pub fn inode_size(mut self, size: u16) -> Self {
        self.inode_size = Some(size);
        self
    }

    /// Set the total inode count.
    pub fn inodes_count(mut self, count: u32) -> Self {
        self.inodes_count = Some(count);
        self
    }

    /// Set bytes per inode.
    pub fn inode_ratio(mut self, ratio: u32) -> Self {
        self.inode_ratio = Some(ratio);
        self
    }

    /// Set the percentage of blocks reserved for root.
    pub fn reserved_percent(mut self, percent: f64) -> Self {
        self.reserved_percent = percent;
        self
    }

    /// Turn the journal off, whatever the profile would do.
    ///
    /// The case RouterOS needs: it cannot replay a journal, so one that ever
    /// goes dirty leaves the filesystem read-only for good.
    pub fn no_journal(mut self) -> Self {
        self.journal = JournalSize::None;
        self
    }

    /// Apply a `mke2fs -O`-style feature list over the profile's features.
    pub fn features(mut self, spec: impl Into<String>) -> Self {
        self.feature_spec = Some(spec.into());
        self
    }

    /// Fix the creation timestamp, making the output reproducible.
    pub fn mkfs_time(mut self, secs: u64) -> Self {
        self.mkfs_time = Some(secs);
        self
    }

    /// Say that the device already reads back as zeros. See
    /// [`Params::zeroed_medium`] for when that is true.
    pub fn zeroed_medium(mut self, zeroed: bool) -> Self {
        self.zeroed_medium = zeroed;
        self
    }

    /// Leave inode tables unwritten.
    pub fn lazy_itable_init(mut self, lazy: bool) -> Self {
        self.lazy_itable_init = lazy;
        self
    }

    /// Bound how many block groups are written concurrently.
    pub fn concurrency(mut self, n: usize) -> Self {
        self.concurrency = Some(n);
        self
    }

    /// Resolve the feature masks: the profile's, then `-O` overrides, then the
    /// adjustments the format itself requires.
    pub fn resolve_features(&self) -> Result<FeatureMasks, String> {
        let mut m = self.profile.features();
        if let Some(spec) = &self.feature_spec {
            m.apply(spec)?;
        }
        match self.journal {
            JournalSize::None => m.compat.remove(CompatFeatures::HAS_JOURNAL),
            // mke2fs: `if (journal_size != 0) ext2fs_set_feature_journal`,
            // after the profile and `-O`: a size asked for is a journal asked
            // for, on an ext2 profile too.
            JournalSize::Blocks(_) | JournalSize::Megabytes(_) => {
                m.compat.insert(CompatFeatures::HAS_JOURNAL)
            }
            JournalSize::Default => {}
        }
        normalise(&mut m)?;
        Ok(m)
    }
}

/// Apply the rules the format imposes on a feature set, and reject the
/// combinations it forbids.
pub fn normalise(m: &mut FeatureMasks) -> Result<(), String> {
    // metadata_csum and the legacy uninit_bg are two answers to the same
    // question. e2fsprogs refuses the pair rather than guessing.
    if m.ro_compat.contains(RoCompatFeatures::METADATA_CSUM)
        && m.ro_compat.contains(RoCompatFeatures::GDT_CSUM)
    {
        return Err("metadata_csum and uninit_bg cannot both be set".into());
    }
    // The orphan file tracks inodes awaiting deletion across a crash, which is
    // a journal's job to replay. mke2fs drops the feature without a journal
    // rather than writing a file nothing will ever read.
    if !m.compat.contains(CompatFeatures::HAS_JOURNAL) {
        m.compat.remove(CompatFeatures::ORPHAN_FILE);
    }

    // A checksum seed only means anything alongside the checksums it seeds.
    if m.incompat.contains(IncompatFeatures::CSUM_SEED)
        && !m.ro_compat.contains(RoCompatFeatures::METADATA_CSUM)
    {
        m.incompat.remove(IncompatFeatures::CSUM_SEED);
    }
    // 64-bit block numbers are only reachable through extents.
    if m.incompat.contains(IncompatFeatures::SIXTY_FOUR_BIT)
        && !m.incompat.contains(IncompatFeatures::EXTENTS)
    {
        return Err("the 64bit feature requires extents".into());
    }
    // Clusters are allocated through extents; `mke2fs` refuses the pair
    // ("Can't support bigalloc feature without extents feature").
    if m.ro_compat.contains(RoCompatFeatures::BIGALLOC)
        && !m.incompat.contains(IncompatFeatures::EXTENTS)
    {
        return Err("the bigalloc feature requires extents".into());
    }
    // A resize inode records reserved GDT blocks, which meta_bg does away with.
    if m.incompat.contains(IncompatFeatures::META_BG) {
        m.compat.remove(CompatFeatures::RESIZE_INODE);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_line_names_its_release() {
        assert_eq!(E2fsprogs::parse("mke2fs 1.47.3 (8-Jul-2025)"), Some(E2fsprogs::V1_47_3));
        assert_eq!(
            E2fsprogs::parse("mke2fs 1.47.4 (6-Mar-2026)\n\tUsing EXT2FS Library version 1.47.4"),
            Some(E2fsprogs::V1_47_4)
        );
        assert_eq!(E2fsprogs::parse("e2fsck 1.47.0 (5-Feb-2023)"), Some(E2fsprogs::V1_47_3));
        assert_eq!(E2fsprogs::parse("mke2fs 1.48.1"), Some(E2fsprogs::V1_47_4));
        assert_eq!(E2fsprogs::parse("mke2fs 1.46.5 (30-Dec-2021)"), None);
        assert_eq!(E2fsprogs::parse("mke2fs: no version here"), None);
        assert_eq!(Params::default().e2fsprogs, E2fsprogs::V1_47_4);
    }

    #[test]
    fn size_classes_match_mke2fs_thresholds() {
        const MIB: u64 = 1024 * 1024;
        assert_eq!(SizeType::of(2 * MIB), SizeType::Floppy);
        assert_eq!(SizeType::of(3 * MIB), SizeType::Small);
        assert_eq!(SizeType::of(64 * MIB), SizeType::Small);
        assert_eq!(SizeType::of(511 * MIB), SizeType::Small);
        assert_eq!(SizeType::of(512 * MIB), SizeType::Default);
        assert_eq!(SizeType::of(1024 * 1024 * MIB), SizeType::Default);
        assert_eq!(SizeType::of(4 * 1024 * 1024 * MIB), SizeType::Big);
        assert_eq!(SizeType::of(16 * 1024 * 1024 * MIB), SizeType::Huge);
    }

    #[test]
    fn a_64mib_filesystem_gets_1k_blocks() {
        // The golden reference from mke2fs 1.47.3 has 1 KiB blocks and 16384
        // inodes for 64 MiB, which is the "small" class rather than the
        // headline defaults.
        let class = SizeType::of(64 * 1024 * 1024);
        assert_eq!(class.block_size(), 1024);
        assert_eq!(class.inode_ratio(), 4096);
        assert_eq!(64 * 1024 * 1024 / class.inode_ratio() as u64, 16384);
    }

    #[test]
    fn ext4_profile_matches_the_golden_feature_set() {
        let m = Profile::Ext4.features();
        assert!(m.compat.contains(CompatFeatures::HAS_JOURNAL));
        assert!(m.compat.contains(CompatFeatures::RESIZE_INODE));
        assert!(m.compat.contains(CompatFeatures::DIR_INDEX));
        assert!(m.compat.contains(CompatFeatures::EXT_ATTR));
        assert!(m.incompat.contains(IncompatFeatures::EXTENTS));
        assert!(m.incompat.contains(IncompatFeatures::SIXTY_FOUR_BIT));
        assert!(m.incompat.contains(IncompatFeatures::FLEX_BG));
        assert!(m.incompat.contains(IncompatFeatures::CSUM_SEED));
        assert!(m.ro_compat.contains(RoCompatFeatures::METADATA_CSUM));
        assert!(m.ro_compat.contains(RoCompatFeatures::EXTRA_ISIZE));
    }

    #[test]
    fn ext2_has_no_journal_and_no_extents() {
        let m = Profile::Ext2.features();
        assert!(!m.compat.contains(CompatFeatures::HAS_JOURNAL));
        assert!(!m.incompat.contains(IncompatFeatures::EXTENTS));
        assert!(m.ro_compat.contains(RoCompatFeatures::SPARSE_SUPER));
    }

    #[test]
    fn no_journal_clears_the_feature_the_profile_set() {
        let p = Params::new(Profile::Ext4).no_journal();
        let m = p.resolve_features().unwrap();
        assert!(!m.compat.contains(CompatFeatures::HAS_JOURNAL));
        // Everything else the profile chose survives.
        assert!(m.incompat.contains(IncompatFeatures::EXTENTS));
    }

    #[test]
    fn csum_seed_is_dropped_without_metadata_csum() {
        let p = Params::new(Profile::Ext4).features("^metadata_csum");
        let m = p.resolve_features().unwrap();
        assert!(!m.incompat.contains(IncompatFeatures::CSUM_SEED));
    }

    #[test]
    fn sixtyfour_bit_without_extents_is_refused() {
        let p = Params::new(Profile::Ext4).features("^extent");
        assert!(p.resolve_features().is_err());
    }

    #[test]
    fn both_checksum_schemes_at_once_is_refused() {
        let p = Params::new(Profile::Ext4).features("uninit_bg");
        assert!(p.resolve_features().is_err());
    }
}
