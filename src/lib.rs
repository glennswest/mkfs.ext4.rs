//! Async, parallel **ext2 / ext3 / ext4** formatter and checker in pure Rust.
//!
//! A from-scratch reimplementation of `mke2fs` and `e2fsck`, written against the
//! [e2fsprogs](https://github.com/tytso/e2fsprogs) source as the reference for
//! every on-disk field, default and geometry rule.
//!
//! # Why this exists
//!
//! Two properties the C tools cannot offer a Rust storage engine:
//!
//! - **Async, and parallel.** [`BlockDevice`] takes `&self` for reads *and*
//!   writes, so one format fans out across block groups and many formats run at
//!   once. A storage engine provisioning volumes formats them concurrently, not
//!   one after another.
//! - **No device round trip.** [`BlockDevice`] is the seam: a consumer formats
//!   its own in-memory or network-backed volume directly, with no loopback, no
//!   `/dev` node and no `mkfs.ext4` subprocess.
//!
//! # If you implement `BlockDevice` yourself
//!
//! **Report your sector size.** [`BlockDevice::logical_sector_size`] defaults to
//! 512, and the block size is never smaller than it. A volume that really
//! exports 4 KiB sectors but inherits the default gets a 1 KiB-block
//! filesystem — valid on paper, and unwritable a block at a time on the device
//! it was made for.
//!
//! ```
//! # use mkfs_ext4::device::BlockDevice;
//! # struct MyVolume;
//! impl MyVolume {
//!     // In your `impl BlockDevice for MyVolume`:
//!     fn logical_sector_size(&self) -> u32 {
//!         4096
//!     }
//! }
//! ```
//!
//! [`FileDevice`] asks the kernel, so a real block device needs nothing. For
//! anything else, override the method. [`params::Params::sector_size`] can
//! raise the sector a format assumes (an image built in a file for a 4 KiB
//! drive), but never lower it below the device's own: `format` uses the larger
//! of the two.
//!
//! # Layout of this crate
//!
//! | Module | What it owns |
//! |---|---|
//! | [`device`] | the [`BlockDevice`] trait and its file / memory implementations |
//! | [`cache`] | a write-back block cache over any [`BlockDevice`], for write-heavy consumers |
//! | [`format`] | the parallel async formatter, [`format()`] and its [`Report`] |
//! | [`fs`] | [`Filesystem`]: open, read and write an existing filesystem |
//! | [`fsck`] | check passes and repair |
//! | [`compare`] | structural diff between two filesystems |
//! | [`mmp`] | multiple mount protection |
//! | [`orphan`] | orphan inode release, as `e2fsck` runs it before checking |
//! | [`read`] | synchronous, `no_std` read-only path over [`BlockReader`] |
//! | [`recovery`] | JBD2 journal replay, as `e2fsck` runs it before checking |
//! | [`fast_commit`] | fast-commit replay after the log, as `e2fsck`'s `ext4_fc_replay` |
//! | [`params`] | `mke2fs` profiles and per-format parameters |
//! | [`layout`] | `mke2fs` geometry |
//! | [`journal`] | JBD2 journal creation and sizing |
//! | [`structs`] | byte-exact on-disk structures |
//! | [`features`] | feature masks and `mke2fs -O` parsing |
//! | [`csum`] | crc32c and crc16 metadata checksums |
//! | [`bytes`] | little-endian field encoding |
//! | [`error`] | [`Error`] and [`Result`] |
//!
//! Everything but `structs`, `layout`, `csum`, `features`, `params`,
//! `journal`, `bytes`, `read` and `error` needs the `std` feature.

#![deny(missing_docs)]
#![forbid(unsafe_code)]
#![cfg_attr(not(feature = "std"), no_std)]

#[macro_use]
extern crate alloc;

pub mod bytes;

#[cfg(feature = "std")]
pub mod cache;
#[cfg(feature = "std")]
pub mod compare;
pub mod csum;
#[cfg(feature = "std")]
pub mod device;
pub mod error;
pub mod features;
#[cfg(feature = "std")]
pub mod fast_commit;
#[cfg(feature = "std")]
pub mod format;
#[cfg(feature = "std")]
pub mod fs;
#[cfg(feature = "std")]
pub mod fsck;
pub mod journal;
pub mod layout;
#[cfg(feature = "std")]
pub mod mmp;
#[cfg(feature = "std")]
pub mod orphan;
pub mod params;
pub mod read;
#[cfg(feature = "std")]
pub mod recovery;
pub mod structs;

// The things a caller reaches for first, so a simple use looks simple.
#[cfg(feature = "std")]
pub use cache::{CacheStats, CachedDevice};
#[cfg(feature = "std")]
pub use compare::{compare, CompareOptions, ComparisonReport};
#[cfg(feature = "std")]
pub use device::{BlockDevice, FileDevice, MemDevice, Prefix};
#[cfg(feature = "std")]
pub use format::{format, Report};
#[cfg(feature = "std")]
pub use fs::Filesystem;
#[cfg(feature = "std")]
pub use fsck::{CheckScope, FsckOptions, FsckReport};
pub use layout::Geometry;
pub use params::{E2fsprogs, JournalSize, Params, Profile};
pub use error::{Error, Result};
pub use read::{BlockReader, Ext4, ReadError};
pub use features::{CompatFeatures, FeatureMasks, IncompatFeatures, RoCompatFeatures};
pub use structs::{
    DirEntry, Extent, GroupDesc, Inode, Superblock, SUPERBLOCK_LEN, SUPERBLOCK_OFFSET,
};
