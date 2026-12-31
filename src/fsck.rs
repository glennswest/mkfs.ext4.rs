//! Checking and repairing.
//!
//! The passes are e2fsck's, and in its order, because the order is the design:
//! each pass establishes what the next one needs.
//!
//! | Pass | Question |
//! |---|---|
//! | 0 | is the superblock and the descriptor table self-consistent? |
//! | 1 | which blocks does each inode claim, and does any block have two owners? |
//! | 2 | are the directory entries well formed, and what do they point at? |
//! | 3 | is every directory reachable from the root? |
//! | 4 | does each inode's link count match the names that refer to it? |
//! | 5 | do the bitmaps and free counters match what passes 1 to 4 found? |
//!
//! Checking never writes. Repair writes only what a pass proved wrong, and
//! records every change in the report, so a caller can see what was done rather
//! than trusting that something was.
//!
//! # Before the passes: the journal and the orphans
//!
//! As `e2fsck` does, a check that may write (repairing or preening) first
//! finishes what the kernel left unfinished, so that the passes read the
//! metadata the filesystem really has:
//!
//! 1. **Journal recovery** ([`crate::recovery`]): a journal that needs
//!    recovery is replayed, the filesystem reloaded and `needs_recovery`
//!    cleared. A journal holding data with the flag clear is `e2fsck`'s
//!    `PR_0_JOURNAL_RUN`: replayed when repairing, a reason to stop when
//!    preening. Fast commits after the log are replayed too
//!    ([`crate::fast_commit`]). A journal this checker cannot replay
//!    (external, a superblock it does not understand) is a Serious problem, and then
//!    nothing at all is written: a repair made beneath an unreplayed journal
//!    is what the next mount's replay would undo. A journal the kernel
//!    aborted (`s_errno`) marks the filesystem as having errors.
//! 2. **Orphan release** ([`crate::orphan`]), after pass 0: inodes the kernel
//!    was freeing are freed, and inodes it was truncating are truncated.
//!
//! Both are reported as notes ([`Problem::is_note`]): they are not repairs,
//! and on their own leave the exit status 0, as in `e2fsck`. Either going
//! wrong part way marks the filesystem not clean, so the full check runs. A
//! read-only check does neither: the journal is noted as skipped, and the
//! passes see the metadata from before the replay, as `e2fsck -n` does.
//!
//! # Damaged descriptors, and a primary superblock that is gone
//!
//! A group descriptor whose bitmaps or inode table cannot be where it says
//! (`ext2fs_check_desc`: outside its group, or outside the filesystem under
//! flex_bg, or on a block other metadata holds) is never repaired in place.
//! Restamping its checksum would turn damage `e2fsck` recovers from into
//! damage it cannot see (#86). As `e2fsck` does ("Group descriptors look
//! bad... trying backup blocks..."), a check other than a preen takes the
//! superblock and the descriptors from a backup and goes on from those; it
//! does the same when the primary superblock does not open at all. This
//! checker asks more of the backup than `e2fsck`, which takes the first with
//! the right magic: its checksums and its descriptors must be sound, and it
//! must describe the same filesystem as a primary that still opens. The
//! backups are tried in order until one passes.
//!
//! With no such backup, or when passes 1 to 4 cannot account for every inode
//! and block from the backup's descriptors, no repair is written. A preening
//! check halts, as `e2fsck -p` does; the journal is replayed first if it needs
//! to be, since that is what mends a descriptor block torn by a crash.
//!
//! # A clean filesystem is skipped
//!
//! As `e2fsck` does it (`check_if_skip` in `e2fsck/unix.c`): unless the caller
//! forces the check, pass 0 runs and then the superblock is asked whether a
//! full check is due. It is due when the filesystem
//!
//! - records errors, or pass 0 found anything wrong,
//! - was not cleanly unmounted,
//! - has a primary superblock whose features, size or UUID differ from the
//!   first backup's (only when repairing, as in `e2fsck`),
//! - has been mounted `s_max_mnt_count` times since its last check,
//! - has a last-check time more than a day in the future, or
//! - has gone `s_checkinterval` seconds since its last check.
//!
//! Two more reasons are this checker's own, and both err towards checking: a
//! journal that needs recovery, and orphan inodes waiting to be released.
//! A check that writes has dealt with both before it gets here, as `e2fsck`
//! has; a read-only check has not, and does not call such a filesystem clean
//! (`e2fsck -n` does).
//!
//! Otherwise the passes do not run. The report's [`FsckReport::scope`] says
//! which of the three happened, and a skipped report takes its counts from the
//! superblock. `e2fsck`'s battery and `broken_system_clock` exceptions do not
//! apply here.
//!
//! # Preening
//!
//! [`FsckOptions::preen`] is `e2fsck -p` (and `-a`), the mode boot scripts and
//! `fsck -A` run in. It repairs what `e2fsck`'s problem table marks
//! `PR_PREEN_OK` — here the link counts, bitmaps and free counts this checker
//! repairs — without asking. Anything else needs a person: as `e2fsck`'s
//! `preenhalt` does, the check stops, the superblock is marked as having
//! errors (so the next boot does not skip it), and the report says
//! [`FsckReport::preen_halted`]. The decision is made before the first repair
//! is written, so a halted check leaves the filesystem as it found it apart
//! from that flag — and from the journal replay and orphan release, which
//! `e2fsck -p` makes too.

#[cfg(not(feature = "std"))]
use alloc::{string::String, vec::Vec};

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::bytes::{get_u32, put_u32};
use crate::csum::{self, GroupDescCsum};
use crate::features::{CompatFeatures, IncompatFeatures, RoCompatFeatures};
use crate::device::BlockDevice;
use crate::error::{Error, Result};
use crate::fs::{Filesystem, BLOCK_SIZES};
use crate::orphan;
use crate::recovery::{self, Journal};
use crate::structs::dirent::{self, file_type};
use crate::structs::htree;
use crate::structs::inode::{iflags, mode, Inode};
use crate::structs::superblock::{ino, state, Superblock, SUPERBLOCK_LEN};
use crate::structs::xattr;

/// How to run the check.
#[derive(Debug, Clone, Default)]
pub struct FsckOptions {
    /// Write the fixes rather than only reporting them.
    pub repair: bool,
    /// Check even when the superblock says the filesystem is clean
    /// (`e2fsck -f`). Without it a clean filesystem that is not due for a
    /// check is skipped; see the module docs.
    pub force: bool,
    /// Repair only what `e2fsck -p` repairs without asking, and stop on
    /// anything else; see the module docs. Writes whether or not
    /// [`Self::repair`] is set.
    pub preen: bool,
}

impl FsckOptions {
    /// Report only; never write. The default, and `e2fsck -n`: a clean
    /// filesystem is skipped unless [`Self::force`] is set as well.
    pub fn check_only() -> Self {
        Self::default()
    }

    /// Report and repair, checking whatever the superblock says: `e2fsck -fy`.
    pub fn repair() -> Self {
        Self {
            repair: true,
            force: true,
            preen: false,
        }
    }

    /// Repair what is safe and stop on anything else: `e2fsck -p`. A clean
    /// filesystem is skipped unless [`Self::force`] is set as well.
    pub fn preen() -> Self {
        Self {
            preen: true,
            ..Self::default()
        }
    }

    /// Whether this run may write: [`Self::repair`] or [`Self::preen`].
    pub fn writes(&self) -> bool {
        self.repair || self.preen
    }

    /// Set [`FsckOptions::force`].
    pub fn force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }
}

/// Whether the passes ran, and why.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CheckScope {
    /// Every pass ran because the caller forced it.
    #[default]
    Forced,
    /// Every pass ran because the superblock made a check due. The reason is
    /// `e2fsck`'s wording: "was not cleanly unmounted", "has been mounted 20
    /// times without being checked".
    Due(String),
    /// The filesystem is clean and not due, so the passes did not run.
    Skipped {
        /// Mounts until a check falls due, when that is five or fewer; `1`
        /// means after the next mount. `e2fsck` prints it after "clean".
        next_check: Option<u32>,
    },
}

/// How bad a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// Worth saying, but not wrong.
    Info,
    /// Wrong, and safe to correct.
    Fixable,
    /// Wrong in a way this implementation will not correct on its own.
    Serious,
}

/// One thing found wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// Which pass found it.
    pub pass: u8,
    /// Stable short identifier, for matching in tests and logs.
    pub code: &'static str,
    /// How bad it is.
    pub severity: Severity,
    /// What is wrong, in a sentence.
    pub message: String,
    /// Whether this run corrected it.
    pub fixed: bool,
}

/// Findings that report something done, or not done, rather than something
/// wrong: journal recovery and orphan release, the work `e2fsck` does before
/// it checks and prints without counting as a fix (`PR_0_ORPHAN_CLEAR_INODE`
/// is `PROMPT_NONE`; "recovering journal" is not a problem at all).
pub const NOTES: &[&str] = &[
    "journal-recovered",
    "journal-recovery-error",
    "journal-recovery-skipped",
    "orphan-released",
    "orphan-release-error",
];

impl Problem {
    /// Whether this is a note ([`NOTES`]): reported, but neither a problem
    /// left nor a repair made, so it changes no exit status.
    pub fn is_note(&self) -> bool {
        NOTES.contains(&self.code)
    }
}

/// The result of a check.
#[derive(Debug, Clone, Default)]
pub struct FsckReport {
    /// Everything found wrong.
    pub problems: Vec<Problem>,
    /// Inodes in use.
    pub inodes_used: u32,
    /// Blocks in use.
    pub blocks_used: u64,
    /// Total inodes.
    pub inodes_count: u32,
    /// Total blocks.
    pub blocks_count: u64,
    /// Directories found.
    pub directories: u32,
    /// Whether the passes ran, and why.
    pub scope: CheckScope,
    /// A preening check found something it may not repair without a person,
    /// and stopped: `e2fsck -p`'s "UNEXPECTED INCONSISTENCY; RUN fsck
    /// MANUALLY". Nothing was repaired, and the superblock now records errors.
    pub preen_halted: bool,
}

impl FsckReport {
    /// Whether the check was skipped because the filesystem is clean.
    pub fn skipped(&self) -> bool {
        matches!(self.scope, CheckScope::Skipped { .. })
    }

    /// Nothing wrong at all. Notes ([`Problem::is_note`]) do not count.
    pub fn is_clean(&self) -> bool {
        self.problems.iter().all(Problem::is_note)
    }

    /// Problems that remain after this run.
    pub fn unfixed(&self) -> impl Iterator<Item = &Problem> {
        self.problems.iter().filter(|p| !p.fixed && !p.is_note())
    }

    /// Whether anything was corrected. A journal replayed or an orphan
    /// released is not a correction, as in `e2fsck`, whose exit status for
    /// those alone is 0.
    pub fn repaired_anything(&self) -> bool {
        self.problems.iter().any(|p| p.fixed && !p.is_note())
    }

    /// The notes: what was done before the check, and why it was skipped.
    pub fn notes(&self) -> impl Iterator<Item = &Problem> {
        self.problems.iter().filter(|p| p.is_note())
    }

    /// An `e2fsck`-compatible exit code.
    ///
    /// 0 clean, 1 errors corrected, 4 errors left uncorrected.
    pub fn exit_code(&self) -> i32 {
        if self.unfixed().next().is_some() {
            4
        } else if self.repaired_anything() {
            1
        } else {
            0
        }
    }

    fn push(&mut self, pass: u8, code: &'static str, severity: Severity, message: String) {
        self.problems.push(Problem {
            pass,
            code,
            severity,
            message,
            fixed: false,
        });
    }

    /// Record a problem and mark it fixed if repairing.
    fn push_fixed(
        &mut self,
        pass: u8,
        code: &'static str,
        severity: Severity,
        message: String,
        repairing: bool,
    ) {
        self.problems.push(Problem {
            pass,
            code,
            severity,
            message,
            fixed: repairing,
        });
    }
}

/// The blocks something owns, held as runs, used to rebuild what should be on
/// disk.
///
/// A `BTreeMap` of run start to run end (exclusive), merged on insert, so the
/// memory is per run of used blocks rather than per block of the device: the
/// trade `e2fsck` has made by default since 1.42 (`EXT2FS_BMAP64_RBTREE`). A
/// flat bitmap was 8 GiB at 256 TiB (#11); a fresh filesystem is a few runs
/// per flex group.
#[derive(Debug, Default, Clone)]
struct BlockRuns {
    runs: BTreeMap<u64, u64>,
    /// Blocks at or past this are ignored, as the device has none there.
    len: u64,
    /// Blocks held, kept as runs merge.
    count: u64,
}

impl BlockRuns {
    fn new(len: u64) -> Self {
        Self {
            len,
            ..Self::default()
        }
    }

    /// Add `start..end`, returning the parts that were already held.
    fn insert(&mut self, start: u64, end: u64) -> Vec<(u64, u64)> {
        let end = end.min(self.len);
        let mut overlaps = Vec::new();
        if start >= end {
            return overlaps;
        }
        let mut lo = start;
        let mut hi = end;
        // A run that starts before `start` and reaches it (or touches it).
        if let Some((&s, &e)) = self.runs.range(..start).next_back() {
            if e >= start {
                if e > start {
                    overlaps.push((start, e.min(end)));
                }
                lo = s;
                hi = hi.max(e);
                self.runs.remove(&s);
            }
        }
        // Runs that start inside `start..=end` are swallowed.
        let inside: Vec<(u64, u64)> = self
            .runs
            .range(start..=end)
            .map(|(&s, &e)| (s, e))
            .collect();
        for (s, e) in inside {
            if s < end {
                overlaps.push((s, e.min(end)));
            }
            hi = hi.max(e);
            self.runs.remove(&s);
        }
        self.runs.insert(lo, hi);
        let held: u64 = overlaps.iter().map(|(s, e)| e - s).sum();
        self.count += (end - start) - held;
        overlaps
    }

    #[cfg(test)]
    fn contains(&self, block: u64) -> bool {
        self.runs
            .range(..=block)
            .next_back()
            .is_some_and(|(_, &e)| e > block)
    }

    fn count(&self) -> u64 {
        self.count
    }

    /// The held parts of `start..end`, in order.
    fn within(&self, start: u64, end: u64) -> impl Iterator<Item = (u64, u64)> + '_ {
        let from = self
            .runs
            .range(..start)
            .next_back()
            .filter(|(_, &e)| e > start)
            .map_or(start, |(&s, _)| s);
        self.runs
            .range(from..end.max(from))
            .map(move |(&s, &e)| (s.max(start), e.min(end)))
            .filter(|(s, e)| s < e)
    }
}

/// Check a filesystem, and repair it if asked.
///
/// A primary superblock that does not open is taken from a backup, unless
/// preening; see the module docs.
pub async fn check<D: BlockDevice>(device: D, options: &FsckOptions) -> Result<FsckReport> {
    let why = match Filesystem::open(&device).await {
        Ok(mut fs) => return check_opened(&mut fs, options).await,
        Err(e @ (Error::Corrupt { .. } | Error::NotExtFilesystem { .. })) if !options.preen => e,
        Err(e) => return Err(e),
    };
    let Some((mut fs, block)) = backup_without_primary(&device).await else {
        return Err(why);
    };
    let mut report = FsckReport::default();
    report.push(
        0,
        "superblock-invalid",
        Severity::Fixable,
        format!("superblock invalid ({why}); using the backup at block {block}"),
    );
    check_from(&mut fs, options, report).await
}

/// Check from the superblock backup at block `backup`, and the descriptors
/// after it: `e2fsck -b BLOCK`, with `-B SIZE` when `block_size` is given.
/// A check that writes replaces the primary superblock and descriptors.
pub async fn check_backup<D: BlockDevice>(
    device: D,
    backup: u64,
    block_size: Option<u32>,
    options: &FsckOptions,
) -> Result<FsckReport> {
    let mut fs = match block_size {
        Some(size) => Filesystem::open_with_backup_at(device, backup, size).await?,
        None => Filesystem::open_with_backup(device, backup).await?,
    };
    check_opened(&mut fs, options).await
}

/// Check an already-opened filesystem.
pub async fn check_opened<D: BlockDevice>(
    fs: &mut Filesystem<D>,
    options: &FsckOptions,
) -> Result<FsckReport> {
    check_from(fs, options, FsckReport::default()).await
}

/// The check, going on from what opening the filesystem already found.
async fn check_from<D: BlockDevice>(
    fs: &mut Filesystem<D>,
    options: &FsckOptions,
    mut report: FsckReport,
) -> Result<FsckReport> {
    let now = unix_now();

    // Journal replay can write before pass 0. Refuse all writes when the
    // primary checksum is bad and no valid backup can establish its layout.
    if options.writes() && fs.superblock().has_metadata_csum() {
        let raw = fs.read_superblock_raw().await?;
        if !fs.superblock().verify_checksum(&raw)
            && !valid_matching_superblock_backup(fs).await?
        {
            report.inodes_count = fs.superblock().inodes_count;
            report.blocks_count = fs.superblock().blocks_count;
            report.push(0, "superblock-csum", Severity::Serious,
                "superblock checksum does not match its contents; no matching valid backup".into());
            return Ok(report);
        }
    }

    // Descriptors nothing can be read through come from a backup, before the
    // journal inode is looked up in one (#86).
    if descriptor_stage(fs, options, &mut report, false).await? {
        return Ok(report);
    }

    // e2fsck_check_ext3_journal and the replay come before anything else
    // reads the metadata: the journal may hold newer copies of any of it.
    let recovering = fs.superblock().feature_incompat.contains(IncompatFeatures::RECOVER);
    let stop = journal_stage(fs, options, &mut report).await?;
    report.inodes_count = fs.superblock().inodes_count;
    report.blocks_count = fs.superblock().blocks_count;
    if stop {
        return Ok(report);
    }
    // The replay may have written descriptors, and a preening check has not
    // settled the ones it found bad.
    if options.writes()
        && (recovering || report.problems.iter().any(|p| p.code == "journal-recovered"))
        && descriptor_stage(fs, options, &mut report, true).await?
    {
        return Ok(report);
    }

    // e2fsck restarts from the beginning when pass 2 finds a name for an
    // inode its descriptor said was never used (PR_2_INOREF_IN_UNUSED,
    // PR_2_INOREF_BG_INO_UNINIT): the descriptor is corrected and pass 1
    // reads the inodes it skipped. Once, as e2fsck's restart flag allows.
    let mut restarted = false;
    let before_passes = report.problems.len();
    let (mut state, desc_csum_fixes, orphan_block_fixes) = loop {
        let mut state = ScanState::new(fs);

        pass0_superblock(fs, &mut report, &mut state).await?;
        // e2fsck's PR_0_GDT_CSUM fix: the descriptor is restamped by the flush
        // at the end of a writing check, its fields as they are (1.47.3 leaves a
        // repaired descriptor byte-identical but for the checksum). Preen makes
        // the same repair (#18). What it let pass 1 skip stays unseen, so pass 5
        // still frees nothing in that group (#42).
        let desc_csum_fixes: Vec<usize> = if options.writes() {
            report
                .problems
                .iter()
                .enumerate()
                .filter(|(_, p)| p.code == "group-desc-csum")
                .map(|(i, _)| i)
                .collect()
        } else {
            Vec::new()
        };
        // Do not write through a primary whose checksum failed unless a valid
        // backup confirms its layout. Even the ordinary end-of-check superblock
        // flush would silently restamp an untrusted primary.
        if options.writes()
            && report.problems.iter().any(|p| p.code == "superblock-csum")
            && !valid_matching_superblock_backup(fs).await?
        {
            return Ok(report);
        }
        // Geometry no pass can walk — every later one sizes inode tables and
        // bitmaps from it, and a zero divides (#41). `open` refuses it already;
        // this is for a handle whose superblock was changed after it opened.
        if report
            .problems
            .iter()
            .any(|p| p.code == "zero-geometry" || p.code == "bad-inode-size")
        {
            return Ok(report);
        }
        // release_orphan_inodes, which e2fsck runs at the end of its superblock
        // checks — never on a read-only check, and not on geometry pass 0 could
        // not trust.
        let pass0_serious = report.problems.iter().any(|p| p.severity == Severity::Serious);
        let orphan_notes = report.problems.len();
        if options.writes() && !pass0_serious && orphan::has_orphans(fs.superblock()) {
            orphan_stage(fs, &mut report, now).await?;
        }
        let orphan_notes = orphan_notes..report.problems.len();
        if !options.force && !restarted {
            match check_due(fs, &report, options, now).await? {
                Some(reason) => report.scope = CheckScope::Due(reason),
                None => return skip(fs, report, options, now).await,
            }
        }
        // e2fsck's check_init_orphan_file: every orphan file block must carry
        // the magic and checksum `ext4_init_orphan_info` checks at mount, or the
        // kernel refuses the filesystem (#32). Rewritten empty when repairing,
        // with the other repairs below, so a preen halt leaves it untouched.
        let mut orphan_block_fixes = Vec::new();
        for (physical, why) in orphan::bad_orphan_file_blocks(fs).await? {
            let (code, what) = match why {
                orphan::BadOrphanBlock::Magic => ("orphan-file-block-magic", "has no orphan block magic"),
                orphan::BadOrphanBlock::Checksum => ("orphan-file-block-csum", "checksum does not match"),
                orphan::BadOrphanBlock::Dirty => ("orphan-file-block-dirty", "is not clean"),
            };
            orphan_block_fixes.push((report.problems.len(), physical));
            report.push(
                0,
                code,
                Severity::Fixable,
                format!("orphan file block {physical} {what}; the kernel will not mount it"),
            );
        }
        pass1_inodes(fs, &mut report, &mut state).await?;
        pass2_directories(fs, &mut report, &mut state).await?;
        if options.writes() && !restarted && !state.unused_refs.is_empty() {
            // What this round has already done stays reported: the orphans
            // it released, and the descriptors the flush below restamps and
            // corrects. The rest is found again by the next round.
            let mut kept: Vec<Problem> = report.problems[orphan_notes].to_vec();
            kept.extend(
                report
                    .problems
                    .iter()
                    .filter(|p| p.code == "entry-in-unused-inodes" || p.code == "group-desc-csum")
                    .cloned()
                    .map(|mut p| {
                        p.fixed = true;
                        p
                    }),
            );
            for &group in &state.unused_refs {
                let desc = &mut fs.group_descs_mut()[group as usize];
                desc.itable_unused = 0;
                desc.flags &= !crate::structs::group_desc::bg_flags::INODE_UNINIT;
            }
            fs.flush_group_descs().await?;
            report.problems.truncate(before_passes);
            report.problems.extend(kept);
            restarted = true;
            continue;
        }
        break (state, desc_csum_fixes, orphan_block_fixes);
    };
    // `check_init_orphan_file`'s answer: orphan_present over an orphan file
    // that is clean (PR_6_ORPHAN_PRESENT_CLEAN_FILE, which a "no" leaves
    // as it is without counting it an error), or one whose blocks this check
    // rewrites clean (cleared without a message, `ret == 2`).
    let clear_orphan_present = {
        let sb = fs.superblock();
        if sb.feature_compat.contains(CompatFeatures::ORPHAN_FILE)
            && sb.feature_ro_compat.contains(RoCompatFeatures::ORPHAN_PRESENT)
        {
            if orphan_block_fixes.is_empty() {
                let index = report.problems.len();
                report.push(
                    6,
                    "orphan-present-clean-file",
                    if options.writes() { Severity::Fixable } else { Severity::Info },
                    "feature orphan_present is set but the orphan file is clean".into(),
                );
                Some(Some(index))
            } else {
                Some(None)
            }
        } else {
            None
        }
    };
    pass3_connectivity(fs, &mut report, &mut state).await?;
    let link_fixes = pass4_link_counts(fs, &mut report, &mut state, options.writes()).await?;

    report.blocks_used = state.blocks.count();
    report.inodes_used = state.inodes_in_use.len() as u32;
    report.directories = state.directories.len() as u32;

    // Passes 0 to 4 have written nothing yet (the journal replay and orphan
    // release before them are not repairs), so this is the last point a
    // preening check can stop without having repaired anything.
    if options.preen && report.problems.iter().any(needs_a_person) {
        return preen_halt(fs, report).await;
    }

    // Descriptors from a backup are written only once every inode and block
    // in use has been found through them. Until then the disk is as the
    // damage left it, and another tool still has everything to work with.
    let unread = state.leftovers_named
        || (!state.leftovers.is_empty() && !state.names_complete);
    if options.writes()
        && fs.backup_block().is_some()
        && (unread || !state.blocks_complete || !state.inodes_complete)
    {
        report.push(
            0,
            "backup-incomplete",
            Severity::Serious,
            "not every inode and block in use could be found from the backup group \
             descriptors; no repair was written"
                .into(),
        );
        return Ok(report);
    }

    if options.writes() {
        if !state.leftovers.is_empty() {
            clear_inodes(fs, &state.leftovers).await?;
            for p in report.problems.iter_mut().filter(|p| p.code == "unwritten-inodes") {
                p.fixed = true;
            }
        }
        for index in desc_csum_fixes {
            report.problems[index].fixed = true;
        }
        for (index, physical) in orphan_block_fixes {
            orphan::reinit_orphan_file_block(fs, physical).await?;
            report.problems[index].fixed = true;
        }
        if let Some(index) = clear_orphan_present {
            fs.superblock_mut().feature_ro_compat.remove(RoCompatFeatures::ORPHAN_PRESENT);
            if let Some(index) = index {
                report.problems[index].fixed = true;
            }
        }
        // Link counts only from a complete count of names (#42).
        if state.names_complete {
            for (index, inum, observed) in link_fixes {
                let mut inode = fs.read_inode(inum).await?;
                inode.links_count = observed;
                fs.write_inode(inum, &inode).await?;
                report.problems[index].fixed = true;
            }
        }
        // PR_1_SET_DTIME, PR_1_BAD_I_BLOCKS.
        for (index, inum, fix) in std::mem::take(&mut state.inode_fixes) {
            let mut inode = fs.read_inode(inum).await?;
            match fix {
                InodeFix::ClearDtime => inode.dtime = 0,
                InodeFix::Blocks(sectors) => inode.blocks = sectors,
            }
            fs.write_inode(inum, &inode).await?;
            report.problems[index].fixed = true;
        }
        // PR_1_BAD_I_SIZE: a directory's size is where its last block ends.
        for (index, inum, size) in std::mem::take(&mut state.dir_size_fixes) {
            let mut inode = fs.read_inode(inum).await?;
            inode.size = size;
            fs.write_inode(inum, &inode).await?;
            report.problems[index].fixed = true;
        }
        // PR_0_GDT_ITABLE_UNUSED: zeroed, as e2fsck zeroes it; pass 1 read
        // the whole table already. The descriptors are flushed at the end.
        if !state.whole_tables.is_empty() {
            for &group in &state.whole_tables {
                fs.group_descs_mut()[group as usize].itable_unused = 0;
            }
            for p in report.problems.iter_mut().filter(|p| p.code == "itable-unused-wrong") {
                p.fixed = true;
            }
        }
        // e2fsck's adjust_extattr_refcount: h_refcount set to the inodes
        // found pointing at the block, its checksum restamped (#42).
        for (index, block, seen) in std::mem::take(&mut state.refcount_fixes) {
            let mut buf = fs.read_block(block).await?;
            put_u32(&mut buf, xattr::block_off::H_REFCOUNT, seen);
            if fs.has_metadata_csum() {
                xattr::stamp_block_csum(&mut buf, fs.csum_seed(), block);
            }
            fs.write_block(block, &buf).await?;
            report.problems[index].fixed = true;
        }
    }
    pass5_bitmaps(fs, &mut report, &mut state, options).await?;

    if options.writes() {
        // The validated backup vouches for the primary's layout; dynamic
        // fields (including s_state) may differ, so restamp after the scan.
        // A primary taken from a backup is replaced by the flushes below.
        for p in report.problems.iter_mut() {
            if ["superblock-csum", "superblock-invalid", "group-descs-bad"].contains(&p.code) {
                p.fixed = true;
            }
        }
        // What e2fsck writes at the end of every full check it may write to:
        // valid if nothing is left wrong, not valid otherwise, and the check
        // recorded, which is what makes the next run skip it.
        let left_wrong = report
            .problems
            .iter()
            .any(|p| !p.fixed && p.severity > Severity::Info);
        let was_valid = fs.superblock().state & state::VALID_FS != 0;
        if left_wrong {
            fs.superblock_mut().state &= !state::VALID_FS;
        } else {
            if !was_valid {
                // e2fsck exits 1 for this alone: marking a filesystem clean
                // is a correction.
                report.push_fixed(
                    0,
                    "marked-clean",
                    Severity::Fixable,
                    "filesystem was not cleanly unmounted; marked clean".into(),
                    true,
                );
            }
            // Clearing the errors flag corrects what pass 0 noted about it.
            for p in &mut report.problems {
                if p.code == "fs-has-errors" {
                    p.fixed = true;
                }
            }
            fs.superblock_mut().state = state::VALID_FS;
        }
        let sb = fs.superblock_mut();
        sb.lastcheck = now;
        sb.mnt_count = 0;
        fs.flush_superblock().await?;
        if fs.backup_block().is_some() && left_wrong {
            // The backups are what recovered this filesystem: they stay as
            // they are until it checks clean (EXT2_FLAG_MASTER_SB_ONLY).
            fs.flush_primary_group_descs().await?;
        } else if report.repaired_anything() || fs.backup_block().is_some() {
            fs.flush_group_descs().await?;
        }
        fs.device().flush().await?;
    }

    Ok(report)
}

/// Settle descriptors [`group_descs_error`] finds impossible (#86): adopt a
/// backup's, or stop. Returns whether the check must stop here.
async fn descriptor_stage<D: BlockDevice>(
    fs: &mut Filesystem<D>,
    options: &FsckOptions,
    report: &mut FsckReport,
    after_journal: bool,
) -> Result<bool> {
    let Some(why) = group_descs_error(fs) else {
        return Ok(false);
    };
    let sb = fs.superblock();
    // A preen may let the log mend a torn descriptor block first. Its blocks
    // carry their own addresses; a fast commit is applied through the
    // descriptors, so not that.
    if options.preen
        && !after_journal
        && sb.feature_incompat.contains(IncompatFeatures::RECOVER)
        && !sb.feature_compat.contains(CompatFeatures::FAST_COMMIT)
    {
        return Ok(false);
    }

    if !options.preen {
        let found = find_backup(fs).await.map(Filesystem::into_state);
        if let Some(found) = found {
            let primary = fs.superblock().clone();
            fs.adopt(found);
            keep_primary_features(fs.superblock_mut(), &primary);
            let sb = fs.superblock_mut();
            // The backup never says so; the primary, still readable, does.
            if primary.feature_incompat.contains(IncompatFeatures::RECOVER) {
                sb.feature_incompat.insert(IncompatFeatures::RECOVER);
            }
            report.push(
                0,
                "group-descs-bad",
                Severity::Fixable,
                format!(
                    "group descriptors look bad ({why}); using the backup at block {}",
                    fs.backup_block().unwrap_or(0)
                ),
            );
            return Ok(false);
        }
    }

    report.inodes_count = fs.superblock().inodes_count;
    report.blocks_count = fs.superblock().blocks_count;
    if !options.force {
        report.scope = CheckScope::Due("contains a file system with errors".into());
    }
    report.push(
        0,
        "group-descs-bad",
        Severity::Serious,
        if options.preen {
            format!("group descriptors look bad ({why})")
        } else {
            format!("group descriptors look bad ({why}), and no backup can replace them")
        },
    );
    // What is wrong with each, for the report only.
    let mut state = ScanState::new(fs);
    pass0_superblock(fs, report, &mut state).await?;
    if options.preen {
        *report = preen_halt(fs, core::mem::take(report)).await?;
    }
    Ok(true)
}

/// The features only the primary superblock tracks — the ones comparing it
/// with a backup ignores — less those that say work is pending.
fn keep_primary_features(sb: &mut Superblock, primary: &Superblock) {
    sb.feature_incompat
        .insert(primary.feature_incompat.intersection(IncompatFeatures::EXTENTS));
    sb.feature_ro_compat.insert(
        primary
            .feature_ro_compat
            .intersection(RoCompatFeatures::LARGE_FILE | RoCompatFeatures::DIR_NLINK),
    );
}

/// `ext2fs_check_desc`: the first descriptor whose block bitmap, inode bitmap
/// or inode table cannot be where it says. Each must lie inside its own
/// group, or anywhere in the filesystem under flex_bg, and hold no block a
/// superblock copy, a descriptor block or an earlier one of them holds.
fn group_descs_error<D: BlockDevice>(fs: &Filesystem<D>) -> Option<String> {
    let sb = fs.superblock();
    if sb.blocks_per_group == 0
        || sb.inodes_per_group == 0
        || sb.inode_size == 0
        || sb.inode_size as u32 > sb.block_size()
        || sb.blocks_count <= sb.first_data_block as u64
    {
        // No groups, or none that can be walked: pass 0 says so.
        return None;
    }
    let flex_bg = sb.feature_incompat.contains(IncompatFeatures::FLEX_BG);
    let itable_blocks = sb.itable_blocks_per_group() as u64;
    let mut held = BlockRuns::new(sb.blocks_count);
    for group in 0..sb.group_count() {
        let first = fs.group_first_block(group);
        held.insert(first, first + fs.super_overhead(group) as u64);
    }
    for (group, desc) in fs.group_descs().iter().enumerate() {
        let (first, end, place) = if flex_bg {
            (sb.first_data_block as u64, sb.blocks_count, "the filesystem")
        } else {
            let first = fs.group_first_block(group as u32);
            let end = (first + sb.blocks_per_group as u64).min(sb.blocks_count);
            (first, end, "its group")
        };
        for (what, block, len) in [
            ("block bitmap", desc.block_bitmap, 1),
            ("inode bitmap", desc.inode_bitmap, 1),
            ("inode table", desc.inode_table, itable_blocks),
        ] {
            let last = block.saturating_add(len);
            if block < first || last > end {
                return Some(format!("group {group} {what} at block {block} is outside {place}"));
            }
            if !held.insert(block, last).is_empty() {
                return Some(format!(
                    "group {group} {what} at block {block} is on other metadata"
                ));
            }
        }
    }
    None
}

/// The first backup that can stand in for the primary of an opened
/// filesystem: sound in itself, and the same filesystem.
async fn find_backup<D: BlockDevice>(fs: &Filesystem<D>) -> Option<Filesystem<&D>> {
    for group in 1..fs.group_count() {
        if !fs.group_has_super(group) {
            continue;
        }
        let block = fs.group_first_block(group);
        let found = sound_backup(fs.device(), group, block, fs.block_size()).await;
        if let Some(found) = found {
            if same_filesystem(found.superblock(), fs.superblock()) {
                return Some(found);
            }
        }
    }
    None
}

/// `e2fsck`'s `get_backup_sb` with no primary to go by: each block size, and
/// in it the groups that hold a backup under every layout (1, and the powers
/// of 3, 5 and 7), for groups of the default size.
async fn backup_without_primary<D: BlockDevice>(device: &D) -> Option<(Filesystem<&D>, u64)> {
    for block_size in BLOCK_SIZES {
        let blocks_per_group = 8 * block_size as u64;
        let groups = device.size() / block_size as u64 / blocks_per_group;
        let groups = groups.min(u32::MAX as u64);
        let mut candidates = BTreeSet::from([1u64]);
        for base in [3u64, 5, 7] {
            let mut group = base;
            while group <= groups {
                candidates.insert(group);
                group *= base;
            }
        }
        for group in candidates {
            let block = group * blocks_per_group + u64::from(block_size == 1024);
            if let Some(fs) = sound_backup(device, group as u32, block, block_size).await {
                return Some((fs, block));
            }
        }
    }
    None
}

/// The filesystem as group `group`'s backup at `block` describes it, if that
/// copy says it is that group's, every checksum it carries verifies, and its
/// descriptors pass [`group_descs_error`].
async fn sound_backup<D: BlockDevice>(
    device: &D,
    group: u32,
    block: u64,
    block_size: u32,
) -> Option<Filesystem<&D>> {
    let fs = Filesystem::open_with_backup_at(device, block, block_size).await.ok()?;
    let sb = fs.superblock();
    let mut raw = vec![0u8; block_size as usize];
    device.read_at(block * block_size as u64, &mut raw).await.ok()?;
    let sound = sb.blocks_count > 0
        && group < fs.group_count()
        && fs.group_first_block(group) == block
        && sb.block_group_nr as u32 == group.min(u16::MAX as u32)
        && sb.verify_checksum(&raw[..SUPERBLOCK_LEN])
        && fs.backup_descs_verified()
        && group_descs_error(&fs).is_none();
    sound.then_some(fs)
}

/// Zero inode-table entries, as `e2fsck` clears an inode that holds garbage.
async fn clear_inodes<D: BlockDevice>(fs: &Filesystem<D>, inodes: &BTreeSet<u32>) -> Result<()> {
    let inode_size = fs.superblock().inode_size as usize;
    // Ascending inodes share table blocks: each is written once.
    let mut held: Option<(u64, Vec<u8>)> = None;
    for &inum in inodes {
        let (_, block, offset) = fs.inode_location(inum)?;
        let mut buf = match held.take() {
            Some((at, buf)) if at == block => buf,
            previous => {
                if let Some((at, buf)) = previous {
                    fs.write_block(at, &buf).await?;
                }
                fs.read_block(block).await?
            }
        };
        buf[offset..offset + inode_size].fill(0);
        held = Some((block, buf));
    }
    if let Some((at, buf)) = held {
        fs.write_block(at, &buf).await?;
    }
    Ok(())
}

/// The journal, before anything else: `e2fsck_check_ext3_journal`, then
/// `e2fsck_run_ext3_journal` when it needs recovery. Returns whether the
/// check must stop here.
async fn journal_stage<D: BlockDevice>(
    fs: &mut Filesystem<D>,
    options: &FsckOptions,
    report: &mut FsckReport,
) -> Result<bool> {
    let sb = fs.superblock().clone();
    let recover = sb.feature_incompat.contains(IncompatFeatures::RECOVER);
    let writes = options.writes();

    if !sb.feature_compat.contains(CompatFeatures::HAS_JOURNAL) {
        if recover {
            // PR_0_JOURNAL_RECOVER_SET, which e2fsck -p fixes unasked.
            report.push_fixed(
                0,
                "recover-flag-without-journal",
                Severity::Fixable,
                "superblock needs_recovery flag is set, but no journal is present".into(),
                writes,
            );
            if writes {
                fs.superblock_mut().feature_incompat.remove(IncompatFeatures::RECOVER);
                fs.flush_superblock().await?;
            }
        }
        return Ok(false);
    }

    let mut journal = match Journal::open(fs).await? {
        Ok(j) => j,
        Err(why) => {
            if !recover {
                // Nothing to replay, and the passes check the journal inode.
                return Ok(false);
            }
            report.push(
                0,
                "journal-unreplayable",
                Severity::Serious,
                format!(
                    "the journal needs recovery, and {why}; mount and unmount the \
                     filesystem to let the kernel replay it, or run e2fsck"
                ),
            );
            if !writes {
                return Ok(false);
            }
            // Repairs made under an unreplayed journal are what the next
            // mount's replay would undo, so none are made.
            if options.preen {
                *report = preen_halt(fs, core::mem::take(report)).await?;
            }
            return Ok(true);
        }
    };

    let has_data = !journal.is_empty();
    if !recover && has_data {
        // PR_0_JOURNAL_RUN: "Journal has data, but recovery flag is clear.
        // Run journal anyway?" — a question, so -p stops on it.
        report.push_fixed(
            0,
            "journal-has-data",
            Severity::Fixable,
            "journal has data, but the needs_recovery flag is clear; journal replayed".into(),
            options.repair && !options.preen,
        );
        if options.preen {
            *report = preen_halt(fs, core::mem::take(report)).await?;
            return Ok(true);
        }
        if !writes {
            report.problems.last_mut().unwrap().message =
                "journal has data, but the needs_recovery flag is clear".into();
            return Ok(false);
        }
    }

    if !recover && !has_data {
        // s_errno says the kernel aborted the journal: the filesystem has
        // errors, whatever its superblock says.
        if journal.header.errno != 0 {
            fs.superblock_mut().state |= state::ERROR_FS;
            if writes {
                journal.clear_errno(fs).await?;
                fs.flush_superblock().await?;
            }
        }
        return Ok(false);
    }

    if !writes {
        report.push(
            0,
            "journal-recovery-skipped",
            Severity::Info,
            "skipping journal recovery because doing a read-only filesystem check".into(),
        );
        if journal.header.errno != 0 {
            fs.superblock_mut().state |= state::ERROR_FS;
        }
        return Ok(false);
    }

    let recovery = recovery::recover(fs, &mut journal).await?;
    // The superblock and descriptors are journalled like any other block.
    fs.reload().await?;
    if fs.backup_block().is_some() {
        // Read from the backup again, which lacks what `sb` was given.
        keep_primary_features(fs.superblock_mut(), &sb);
    }
    let sb = fs.superblock_mut();
    sb.feature_incompat.remove(IncompatFeatures::RECOVER);
    if !recovery.errors.is_empty() {
        // e2fsck_clear_recover(ctx, error): a full check is due.
        sb.state &= !state::VALID_FS;
    }
    if recovery.errno != 0 {
        sb.state |= state::ERROR_FS;
    }
    fs.flush_superblock().await?;
    fs.device().flush().await?;

    report.push_fixed(
        0,
        "journal-recovered",
        Severity::Info,
        if recovery.fast_commit_records > 0 {
            format!(
                "recovering journal: {} transactions, {} blocks replayed, {} revoked, \
                 {} fast commit records",
                recovery.transaction_count(),
                recovery.blocks_replayed,
                recovery.revoke_hits,
                recovery.fast_commit_records
            )
        } else {
            format!(
                "recovering journal: {} transactions, {} blocks replayed, {} revoked",
                recovery.transaction_count(),
                recovery.blocks_replayed,
                recovery.revoke_hits
            )
        },
        true,
    );
    for error in recovery.errors {
        report.push(0, "journal-recovery-error", Severity::Info, error);
    }
    Ok(false)
}

/// Release the orphans, and note each, as `e2fsck`'s `release_orphan_inodes`
/// does. A release that stops part way leaves the filesystem not clean, so
/// the full check runs.
async fn orphan_stage<D: BlockDevice>(
    fs: &mut Filesystem<D>,
    report: &mut FsckReport,
    now: u64,
) -> Result<()> {
    let released = orphan::release_orphans(fs, now as u32).await?;
    for r in &released.released {
        report.push_fixed(0, "orphan-released", Severity::Info, r.message(), true);
    }
    if released.skipped_for_errors {
        report.push(
            0,
            "orphan-release-error",
            Severity::Info,
            "orphan list not processed: the filesystem records errors".into(),
        );
    }
    if !released.errors.is_empty() {
        for e in released.errors {
            report.push(0, "orphan-release-error", Severity::Info, e);
        }
        fs.superblock_mut().state &= !state::VALID_FS;
        fs.flush_superblock().await?;
    }
    Ok(())
}

/// `EXT2_LINK_MAX`: past it a directory's link count is 1 (`dir_nlink`).
const EXT2_LINK_MAX: u32 = 65000;

/// What `e2fsck -p` repairs without asking: the problems `e2fsck`'s problem
/// table flags `PR_PREEN_OK` that this checker repairs (`PR_4_BAD_REF_COUNT`,
/// pass 5's bitmap differences and free counts).
const PREEN_OK: &[&str] = &[
    // PR_0_GDT_CSUM: real `e2fsck -p` restamps it (1.47.3, #18).
    "group-desc-csum",
    "recover-flag-without-journal",
    "link-count-wrong",
    "dir-link-overflow",
    // PR_6_ORPHAN_BLOCK_DIRTY, PR_6_ORPHAN_PRESENT_CLEAN_FILE.
    "orphan-file-block-dirty",
    "orphan-present-clean-file",
    // PR_0_GDT_ITABLE_UNUSED, PR_2_INOREF_IN_UNUSED /
    // PR_2_INOREF_BG_INO_UNINIT, PR_1_BAD_I_SIZE.
    "itable-unused-wrong",
    "entry-in-unused-inodes",
    "dir-size-wrong",
    // PR_1_SET_DTIME, PR_1_BAD_I_BLOCKS.
    "deleted-but-linked",
    "i-blocks-wrong",
    "block-bitmap-differs",
    "inode-bitmap-differs",
    "group-free-blocks-wrong",
    "group-free-inodes-wrong",
    "group-dir-count-wrong",
    "superblock-free-blocks-wrong",
    "superblock-free-inodes-wrong",
];

/// Whether a finding stops a preening check.
fn needs_a_person(problem: &Problem) -> bool {
    problem.severity > Severity::Info && !PREEN_OK.contains(&problem.code)
}

/// `e2fsck`'s `preenhalt`: record that the filesystem has errors, so the next
/// boot checks it again rather than skipping it, and stop.
async fn preen_halt<D: BlockDevice>(
    fs: &mut Filesystem<D>,
    mut report: FsckReport,
) -> Result<FsckReport> {
    fs.superblock_mut().state |= state::ERROR_FS;
    fs.flush_superblock().await?;
    fs.device().flush().await?;
    report.preen_halted = true;
    Ok(report)
}

/// Seconds since the epoch, as `e2fsck`'s `ctx->now`.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// How far in the future a last-check time may be before it counts as wrong:
/// `e2fsck`'s default `time_fudge`, for clocks set to local time.
const TIME_FUDGE: u64 = 86_400;

/// Why a full check is due, or `None` if the filesystem may be skipped.
///
/// `e2fsck`'s `check_if_skip`, in its order, with the two reasons of this
/// checker's own described in the module docs.
async fn check_due<D: BlockDevice>(
    fs: &Filesystem<D>,
    report: &FsckReport,
    options: &FsckOptions,
    now: u64,
) -> Result<Option<String>> {
    let sb = fs.superblock();

    // e2fsck's check_super_block marks the filesystem invalid for what it
    // finds, and an invalid filesystem is one "with errors".
    let pass0_found = report.problems.iter().any(|p| p.severity > Severity::Info);
    if sb.state & state::ERROR_FS != 0 || pass0_found {
        return Ok(Some("contains a file system with errors".into()));
    }
    if sb.state & state::VALID_FS == 0 {
        return Ok(Some("was not cleanly unmounted".into()));
    }
    if sb.feature_incompat.contains(IncompatFeatures::RECOVER) {
        return Ok(Some("needs journal recovery".into()));
    }
    if sb.last_orphan != 0 || sb.feature_ro_compat.contains(RoCompatFeatures::ORPHAN_PRESENT) {
        return Ok(Some("has orphan inodes to release".into()));
    }
    // Asked for by `-b`: the primary is what the check is to replace.
    if fs.backup_block().is_some() {
        return Ok(Some("is being checked from a backup superblock".into()));
    }
    // e2fsck compares against the backup only when it could rewrite the
    // backups, so never on a read-only check.
    if options.writes() && backup_superblock_differs(fs).await? {
        return Ok(Some("primary superblock features different from backup".into()));
    }
    if sb.max_mnt_count > 0 && sb.mnt_count as i32 >= sb.max_mnt_count as i32 {
        return Ok(Some(format!(
            "has been mounted {} times without being checked",
            sb.mnt_count
        )));
    }
    let mut lastcheck = sb.lastcheck;
    if lastcheck > now {
        lastcheck = lastcheck.saturating_sub(TIME_FUDGE);
    }
    if sb.checkinterval != 0 && now < lastcheck {
        return Ok(Some("has filesystem last checked time in the future".into()));
    }
    if sb.checkinterval != 0 && now - lastcheck >= sb.checkinterval as u64 {
        return Ok(Some(format!(
            "has gone {} days without being checked",
            now.saturating_sub(sb.lastcheck) / 86_400
        )));
    }
    Ok(None)
}

/// `e2fsck`'s `check_backup_super_block`: the first backup that decodes is
/// compared for features (less the ones only the primary tracks), size and
/// UUID.
async fn backup_superblock_differs<D: BlockDevice>(fs: &Filesystem<D>) -> Result<bool> {
    let sb = fs.superblock();
    for group in 1..fs.group_count() {
        if !fs.group_has_super(group) {
            continue;
        }
        let block = fs.read_block(fs.group_first_block(group)).await?;
        let Ok(backup) = Superblock::decode(&block[..SUPERBLOCK_LEN]) else {
            continue;
        };
        return Ok(backup.feature_compat != sb.feature_compat
            || backup.feature_incompat.difference(INCOMPAT_IGNORE)
                != sb.feature_incompat.difference(INCOMPAT_IGNORE)
            || backup.feature_ro_compat.difference(RO_COMPAT_IGNORE)
                != sb.feature_ro_compat.difference(RO_COMPAT_IGNORE)
            || backup.blocks_count != sb.blocks_count
            || backup.inodes_count != sb.inodes_count
            || backup.uuid != sb.uuid);
    }
    Ok(false)
}

/// A checksum-valid backup that vouches for the primary's immutable layout.
/// The first backup is not necessarily current for state, counters or time.
async fn valid_matching_superblock_backup<D: BlockDevice>(fs: &Filesystem<D>) -> Result<bool> {
    let sb = fs.superblock();
    for group in 1..fs.group_count() {
        if !fs.group_has_super(group) {
            continue;
        }
        let block = fs.read_block(fs.group_first_block(group)).await?;
        let Ok(backup) = Superblock::decode(&block[..SUPERBLOCK_LEN]) else {
            continue;
        };
        if !backup.verify_checksum(&block[..SUPERBLOCK_LEN]) || backup.block_group_nr as u32 != group {
            continue;
        }
        if same_filesystem(&backup, sb) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Features the kernel sets in the primary superblock alone, which a backup
/// is not compared on: `e2fsck`'s `FEATURE_INCOMPAT_IGNORE`.
const INCOMPAT_IGNORE: IncompatFeatures =
    IncompatFeatures::EXTENTS.union(IncompatFeatures::RECOVER);
/// `e2fsck`'s `FEATURE_RO_COMPAT_IGNORE`.
const RO_COMPAT_IGNORE: RoCompatFeatures = RoCompatFeatures::LARGE_FILE
    .union(RoCompatFeatures::DIR_NLINK)
    .union(RoCompatFeatures::ORPHAN_PRESENT);

/// Whether two superblocks describe the same filesystem, laid out the same.
fn same_filesystem(backup: &Superblock, sb: &Superblock) -> bool {
    backup.uuid == sb.uuid
        && backup.blocks_count == sb.blocks_count
        && backup.inodes_count == sb.inodes_count
        && backup.first_data_block == sb.first_data_block
        && backup.log_block_size == sb.log_block_size
        && backup.blocks_per_group == sb.blocks_per_group
        && backup.inodes_per_group == sb.inodes_per_group
        && backup.inode_size == sb.inode_size
        && backup.desc_size() == sb.desc_size()
        && backup.feature_compat == sb.feature_compat
        && backup.feature_incompat.difference(INCOMPAT_IGNORE)
            == sb.feature_incompat.difference(INCOMPAT_IGNORE)
        && backup.feature_ro_compat.difference(RO_COMPAT_IGNORE)
            == sb.feature_ro_compat.difference(RO_COMPAT_IGNORE)
}

/// Skip a clean filesystem, as `e2fsck` does once `check_if_skip` finds no
/// reason to check.
async fn skip<D: BlockDevice>(
    fs: &mut Filesystem<D>,
    mut report: FsckReport,
    options: &FsckOptions,
    now: u64,
) -> Result<FsckReport> {
    // Pass 0 found nothing that forces a check; its findings go unreported,
    // as e2fsck says nothing on this path but "clean". What was done before
    // the check — "recovering journal" — it has already printed.
    report.problems.retain(Problem::is_note);

    // A kernel keeps the free counts in the group descriptors and lets the
    // superblock's drift. e2fsck brings them into line when it may write, for
    // anyone reading them with dumpe2fs, and does not count it as a repair.
    if options.writes() {
        // Descriptors count clusters, the superblock blocks (#12).
        let bits = fs.superblock().cluster_bits();
        let free_blocks: u64 = fs
            .group_descs()
            .iter()
            .map(|d| (d.free_blocks_count as u64) << bits)
            .sum();
        let free_inodes: u32 = fs.group_descs().iter().map(|d| d.free_inodes_count).sum();
        let sb = fs.superblock_mut();
        if sb.free_blocks_count != free_blocks || sb.free_inodes_count != free_inodes {
            sb.free_blocks_count = free_blocks;
            sb.free_inodes_count = free_inodes;
            fs.flush_superblock().await?;
            fs.device().flush().await?;
        }
    }

    let sb = fs.superblock();
    report.inodes_used = sb.inodes_count.saturating_sub(sb.free_inodes_count);
    report.blocks_used = sb.blocks_count.saturating_sub(sb.free_blocks_count);

    let mut next_check: i64 = 100_000;
    if sb.max_mnt_count > 0 {
        next_check = (sb.max_mnt_count as i64 - sb.mnt_count as i64).max(1);
    }
    if sb.checkinterval != 0 && now.saturating_sub(sb.lastcheck) >= sb.checkinterval as u64 {
        next_check = 1;
    }
    report.scope = CheckScope::Skipped {
        next_check: (next_check <= 5).then_some(next_check as u32),
    };
    Ok(report)
}

/// A field pass 1 rewrites in an inode.
#[derive(Debug, Clone, Copy)]
enum InodeFix {
    /// `i_dtime` = 0 on an inode with links (PR_1_SET_DTIME).
    ClearDtime,
    /// `i_blocks` = the sectors the inode owns (PR_1_BAD_I_BLOCKS).
    Blocks(u64),
}

/// What the passes accumulate.
struct ScanState {
    /// Blocks claimed by metadata or by some inode.
    blocks: BlockRuns,
    /// Blocks claimed more than once.
    duplicates: BTreeSet<u64>,
    /// Inodes that are in use, and whether each is a directory.
    inodes_in_use: BTreeSet<u32>,
    /// Directories found in pass 1.
    directories: BTreeSet<u32>,
    /// Link counts observed from directory entries. Wider than
    /// `i_links_count`: a directory can have more names than it can count
    /// (`dir_nlink`).
    observed_links: BTreeMap<u32, u32>,
    /// Groups whose `bg_itable_unused` pass 0 found impossible (more than the
    /// group's free inodes, or than it has): pass 1 reads their whole inode
    /// table, as e2fsck does once PR_0_GDT_ITABLE_UNUSED has zeroed it.
    whole_tables: BTreeSet<u32>,
    /// Groups a directory entry reached into the unused part of
    /// (PR_2_INOREF_IN_UNUSED / PR_2_INOREF_BG_INO_UNINIT): the inode pass 1
    /// skipped is named, so the check restarts with that part read.
    unused_refs: BTreeSet<u32>,
    /// Directories whose `i_size` disagrees with the blocks they map
    /// (PR_1_BAD_I_SIZE), as (problem index, inode, size to set).
    dir_size_fixes: Vec<(usize, u32, u64)>,
    /// Inode fields pass 1 found wrong and e2fsck rewrites, as (problem
    /// index, inode, what to set).
    inode_fixes: Vec<(usize, u32, InodeFix)>,
    /// Parent directory of each directory, as its own ".." claims it. Only a
    /// claim: pass 3 checks it against `children`, never walks it (#42).
    parents: BTreeMap<u32, u32>,
    /// Which directories name which subdirectories, from ordinary entries —
    /// never "." or "..", so a directory whose name was removed from its
    /// parent is not reached through its own ".." (#42). Pass 3 walks this.
    children: BTreeMap<u32, Vec<u32>>,
    /// Directories pass 3 could not reach from the root. Their link counts
    /// are left alone: the name they lack is the problem, not the count.
    disconnected: BTreeSet<u32>,
    /// Groups whose descriptor checksum failed in pass 0, so their
    /// `bg_itable_unused` cannot be trusted to skip inodes.
    untrusted_groups: BTreeSet<u32>,
    /// Whether pass 1 found every block every inode owns: false when a block
    /// map could not be walked, or inodes went unread on a descriptor that
    /// failed its checksum. Pass 5 then never frees a block (#42): a block
    /// missing from `blocks` may still be some file's data.
    blocks_complete: bool,
    /// Whether pass 1 read every inode that may be in use (false for the
    /// same skipped inodes), so the inode bitmap and counts can be rebuilt.
    inodes_complete: bool,
    /// Inode-table entries a backup's descriptors say were never used, and
    /// that hold something without an inode's checksum: what the medium held
    /// before a lazily initialised table (#86). Not in use, and zeroed by a
    /// repair, since the descriptors no longer say to skip them.
    leftovers: BTreeSet<u32>,
    /// A directory names one of `leftovers`, so it was a real inode after all.
    leftovers_named: bool,
    /// Whether pass 2 read every directory block, so the names counted are
    /// every name there is and link counts can be set from them.
    names_complete: bool,
    /// Extended-attribute blocks (`i_file_acl`) seen so far: one block may be
    /// shared by many inodes, so each is claimed once and its references
    /// counted against `h_refcount` after pass 1.
    xattr_blocks: BTreeMap<u64, XattrRefs>,
    /// The reference counts to correct, as (problem index, block, count),
    /// made by the caller once it knows it may write.
    refcount_fixes: Vec<(usize, u64, u32)>,
    /// Under bigalloc (#12), the clusters claimed so far, each owner's
    /// claimed once: two inodes in one cluster, or an inode in a cluster
    /// metadata holds, is a cluster owned twice, as `e2fsck`'s cluster
    /// `block_found_map` sees it. Unused without bigalloc, where `blocks`
    /// already is per cluster.
    clusters: BlockRuns,
    /// Clusters claimed more than once.
    duplicate_clusters: BTreeSet<u64>,
    /// Blocks per cluster, as a power of two.
    cluster_bits: u32,
    /// Blocks metadata owns, per group, so pass 5 can rebuild bitmaps.
    inodes_per_group: u32,
    first_ino: u32,
}

impl ScanState {
    fn new<D: BlockDevice>(fs: &Filesystem<D>) -> Self {
        Self {
            blocks: BlockRuns::new(fs.superblock().blocks_count),
            duplicates: BTreeSet::new(),
            inodes_in_use: BTreeSet::new(),
            directories: BTreeSet::new(),
            observed_links: BTreeMap::new(),
            whole_tables: BTreeSet::new(),
            unused_refs: BTreeSet::new(),
            dir_size_fixes: Vec::new(),
            inode_fixes: Vec::new(),
            parents: BTreeMap::new(),
            children: BTreeMap::new(),
            disconnected: BTreeSet::new(),
            untrusted_groups: BTreeSet::new(),
            blocks_complete: true,
            inodes_complete: true,
            leftovers: BTreeSet::new(),
            leftovers_named: false,
            names_complete: true,
            xattr_blocks: BTreeMap::new(),
            refcount_fixes: Vec::new(),
            clusters: BlockRuns::new(
                fs.superblock().blocks_count >> fs.superblock().cluster_bits(),
            ),
            duplicate_clusters: BTreeSet::new(),
            cluster_bits: fs.superblock().cluster_bits(),
            inodes_per_group: fs.superblock().inodes_per_group,
            first_ino: fs.superblock().first_ino,
        }
    }

    /// Claim, for one owner, the clusters holding its blocks: `runs` of
    /// blocks, merged first so an owner never collides with itself.
    fn claim_clusters(&mut self, runs: &BlockRuns) {
        if self.cluster_bits == 0 {
            return;
        }
        let bits = self.cluster_bits;
        let mut own = BlockRuns::new(self.clusters.len);
        for (s, e) in runs.within(0, u64::MAX) {
            own.insert(s >> bits, ((e - 1) >> bits) + 1);
        }
        for (s, e) in own.within(0, u64::MAX) {
            for (a, b) in self.clusters.insert(s, e) {
                self.duplicate_clusters.extend(a..b);
            }
        }
    }

    /// Claim a block, noting a collision if someone already had it.
    fn claim(&mut self, block: u64) {
        self.claim_range(block, block.saturating_add(1));
    }

    /// Claim `start..end`, noting every block someone already had.
    fn claim_range(&mut self, start: u64, end: u64) {
        for (s, e) in self.blocks.insert(start, end) {
            self.duplicates.extend(s..e);
        }
    }
}

/// One extended-attribute block's references, as `e2fsck`'s `ea_refcount`.
struct XattrRefs {
    /// `h_refcount` on disk, or `None` when the block was not a valid one
    /// (already reported, so its count is not argued with as well).
    on_disk: Option<u32>,
    /// Whether its checksum verified (or the filesystem keeps none). A
    /// refcount repair restamps the checksum, so it is made only on a block
    /// whose contents are otherwise known good.
    csum_ok: bool,
    /// Inodes found pointing at it.
    seen: u32,
}

/// Account for an inode's extended-attribute block, `e2fsck`'s
/// `check_ext_attr`: `Ok(true)` when the inode owns a block that counts toward
/// its `i_blocks`.
///
/// The block is claimed once however many inodes share it (`h_refcount` > 1,
/// which `mkfs.ext4 -d` writes for inodes with identical attributes), so a
/// shared block is not a block owned twice; each sharer still counts it in
/// its own `i_blocks`. The block itself is checked on its first reference:
/// magic, `h_blocks == 1`, and the metadata_csum checksum.
async fn pass1_xattr_block<D: BlockDevice>(
    fs: &Filesystem<D>,
    report: &mut FsckReport,
    state: &mut ScanState,
    inum: u32,
    block: u64,
) -> Result<bool> {
    if block == 0 {
        return Ok(false);
    }
    let sb = fs.superblock();
    if block < sb.first_data_block as u64 || block >= sb.blocks_count {
        report.push(
            1,
            "xattr-block-out-of-range",
            Severity::Serious,
            format!("inode {inum} extended attribute block {block} is outside the filesystem"),
        );
        return Ok(false);
    }
    if let Some(refs) = state.xattr_blocks.get_mut(&block) {
        refs.seen += 1;
        return Ok(true);
    }

    let buf = fs.read_block(block).await?;
    let magic = get_u32(&buf, xattr::block_off::H_MAGIC);
    let h_blocks = get_u32(&buf, xattr::block_off::H_BLOCKS);
    let mut valid = true;
    let mut csum_ok = true;
    if magic != xattr::XATTR_MAGIC || h_blocks != 1 {
        report.push(
            1,
            "xattr-block-bad",
            Severity::Serious,
            format!(
                "inode {inum} extended attribute block {block} is not one \
                 (magic {magic:#010x}, h_blocks {h_blocks})"
            ),
        );
        valid = false;
    } else if fs.has_metadata_csum()
        && !xattr::verify_block_csum(&buf, fs.csum_seed(), block)
    {
        report.push(
            1,
            "xattr-block-csum",
            Severity::Serious,
            format!("inode {inum} extended attribute block {block} checksum does not match its contents"),
        );
        csum_ok = false;
    }
    state.claim(block);
    state.xattr_blocks.insert(
        block,
        XattrRefs {
            on_disk: valid.then(|| get_u32(&buf, xattr::block_off::H_REFCOUNT)),
            csum_ok,
            seen: 1,
        },
    );
    Ok(true)
}

/// Pass 0 — the superblock and the group descriptors.
async fn pass0_superblock<D: BlockDevice>(
    fs: &Filesystem<D>,
    report: &mut FsckReport,
    state: &mut ScanState,
) -> Result<()> {
    let sb = fs.superblock().clone();

    if sb.state & state::ERROR_FS != 0 {
        report.push(
            0,
            "fs-has-errors",
            Severity::Info,
            "superblock records that errors were detected on this filesystem".into(),
        );
    }
    if sb.blocks_per_group == 0 || sb.inodes_per_group == 0 {
        report.push(
            0,
            "zero-geometry",
            Severity::Serious,
            "superblock geometry is zero; the filesystem cannot be walked".into(),
        );
        return Ok(());
    }
    if sb.inode_size == 0 || (sb.inode_size as u32) > sb.block_size() {
        report.push(
            0,
            "bad-inode-size",
            Severity::Serious,
            format!(
                "inode size {} is impossible for {}-byte blocks",
                sb.inode_size,
                sb.block_size()
            ),
        );
        // The rest of this pass sizes inode tables from it (#41).
        return Ok(());
    }

    // A journal the superblock advertises but does not have.
    //
    // `has_journal` with no journal inode is a shape `mke2fs` never emits and
    // a kernel will not mount: it looks the inode up, finds nothing, and
    // refuses. This check exists because the formatter produced exactly that
    // on filesystems under the journal size class's floor and every pass here
    // passed it — a writer's output verified only by its own reader (#3).
    if sb.feature_compat.contains(CompatFeatures::HAS_JOURNAL) && sb.journal_inum == 0 {
        report.push(
            0,
            "journal-advertised-but-absent",
            Severity::Serious,
            "superblock sets has_journal but names no journal inode; a kernel will \
             refuse to mount this filesystem"
                .into(),
        );
    }

    // The superblock's own checksum, when it carries one.
    // One that did not open at all has been reported as such.
    if sb.has_metadata_csum() && !report.problems.iter().any(|p| p.code == "superblock-invalid") {
        let buf = fs.read_superblock_raw().await?;
        if !sb.verify_checksum(&buf) {
            report.push(
                0,
                "superblock-csum",
                Severity::Serious,
                "superblock checksum does not match its contents".into(),
            );
        }
    }

    // Claim the blocks the filesystem's own structure occupies. Doing it here
    // rather than in pass 5 means pass 1 can notice a file that claims a block
    // metadata already owns.
    for group in 0..sb.group_count() {
        let first = fs.group_first_block(group);
        // Superblock copy and descriptors, however many this group holds.
        // Under meta_bg a group can carry a superblock backup and no
        // descriptor block, or a descriptor block and no superblock.
        state.claim_range(first, first + fs.super_overhead(group) as u64);

        let Some(desc) = fs.group_descs().get(group as usize) else {
            continue;
        };

        // Are the descriptor's own pointers inside the filesystem?
        for (what, block) in [
            ("block bitmap", desc.block_bitmap),
            ("inode bitmap", desc.inode_bitmap),
            ("inode table", desc.inode_table),
        ] {
            if block == 0 || block >= sb.blocks_count {
                report.push(
                    0,
                    "bad-desc-pointer",
                    Severity::Serious,
                    format!("group {group} {what} points at block {block}, outside the filesystem"),
                );
            }
        }

        state.claim(desc.block_bitmap);
        state.claim(desc.inode_bitmap);
        state.claim_range(
            desc.inode_table,
            desc.inode_table
                .saturating_add(sb.itable_blocks_per_group() as u64),
        );

        // The descriptor checksum.
        if fs.csum_scheme() != GroupDescCsum::None {
            let expect = fs.group_desc_csum(group, desc);
            if desc.checksum != expect {
                state.untrusted_groups.insert(group);
                report.push(
                    0,
                    "group-desc-csum",
                    Severity::Fixable,
                    format!(
                        "group {group} descriptor checksum is {:#06x}, computed {expect:#06x}",
                        desc.checksum
                    ),
                );
            }
            // PR_0_GDT_ITABLE_UNUSED: more unused inodes than free ones, or
            // than the group has, is a count nothing may skip by.
            if desc.itable_unused > desc.free_inodes_count
                || desc.itable_unused > sb.inodes_per_group
            {
                state.whole_tables.insert(group);
                report.push(
                    0,
                    "itable-unused-wrong",
                    Severity::Fixable,
                    format!(
                        "group {group} descriptor has invalid unused inodes count {}",
                        desc.itable_unused
                    ),
                );
            }
        }
    }

    // Block 0 of a 1 KiB filesystem is not part of any group.
    state.claim_range(0, sb.first_data_block as u64);

    // The multiple-mount-protection block belongs to no inode and no group's
    // metadata, so nothing else would ever claim it.
    if sb
        .feature_incompat
        .contains(crate::features::IncompatFeatures::MMP)
        && sb.mmp_block >= sb.first_data_block as u64
        && sb.mmp_block < sb.blocks_count
    {
        state.claim(sb.mmp_block);
    }

    // Under bigalloc, every cluster the metadata touches, as one owner:
    // the superblock, descriptors and bitmaps share clusters by design.
    let metadata = state.blocks.clone();
    state.claim_clusters(&metadata);

    Ok(())
}

/// Pass 1 — inodes, and the blocks they claim.
async fn pass1_inodes<D: BlockDevice>(
    fs: &Filesystem<D>,
    report: &mut FsckReport,
    state: &mut ScanState,
) -> Result<()> {
    let sb = fs.superblock().clone();
    let inode_size = sb.inode_size as usize;
    // `i_blocks` counts clusters' sectors under bigalloc (#12), as
    // `e2fsck` multiplies its cluster count by `EXT2FS_CLUSTER_RATIO`.
    let sectors_per_cluster = sb.cluster_size() as u64 / 512;
    let bits = sb.cluster_bits();

    for group in 0..sb.group_count() {
        // Inodes at the end of a group that were never used need not be read.
        // Skipping them is what makes checking a large, empty filesystem quick,
        // and it is only safe because the group descriptor is checksummed.
        // INODE_UNINIT is a group none of whose inodes was ever used
        // (`ext2fs_get_next_inode_full` skips it under group checksums).
        let unused = fs
            .group_descs()
            .get(group as usize)
            .filter(|_| fs.csum_scheme() != GroupDescCsum::None)
            .filter(|_| !state.whole_tables.contains(&group))
            .map(|d| {
                if d.flags & crate::structs::group_desc::bg_flags::INODE_UNINIT != 0 {
                    sb.inodes_per_group
                } else {
                    d.itable_unused.min(sb.inodes_per_group)
                }
            })
            .unwrap_or(0);
        let live = sb.inodes_per_group - unused;
        // An inode table pass 0 found outside the filesystem cannot be read;
        // what its inodes own goes unseen, so nothing is freed or recounted.
        let table = fs.group_descs().get(group as usize).map_or(0, |d| d.inode_table);
        if table == 0
            || table.saturating_add(sb.itable_blocks_per_group() as u64) > sb.blocks_count
        {
            state.blocks_complete = false;
            state.inodes_complete = false;
            continue;
        }
        // Skipping them on a descriptor that failed its checksum is trusting
        // the one field that cannot be: whatever those inodes own goes
        // unseen, so nothing may be freed or recounted on this scan (#42).
        if unused > 0 && state.untrusted_groups.contains(&group) {
            state.blocks_complete = false;
            state.inodes_complete = false;
        }

        for within in 0..live {
            let inum = group * sb.inodes_per_group + within + 1;
            if inum > sb.inodes_count {
                break;
            }

            let raw = fs.read_inode_raw(inum).await?;
            let reserved = inum < sb.first_ino;
            if !reserved
                && within >= sb.inodes_per_group - fs.never_used(group)
                && fs.has_metadata_csum()
                && raw.iter().any(|&b| b != 0)
                && !Inode::verify_checksum(&raw, inode_size, true, fs.csum_seed(), inum)?
            {
                state.leftovers.insert(inum);
                continue;
            }
            let inode = Inode::decode(&raw, inode_size)?;

            let in_use = reserved || inode.links_count > 0;
            if !in_use {
                continue;
            }
            state.inodes_in_use.insert(inum);

            // The inode's own checksum.
            if fs.has_metadata_csum()
                && !Inode::verify_checksum(&raw, inode_size, true, fs.csum_seed(), inum)?
            {
                report.push(
                    1,
                    "inode-csum",
                    Severity::Serious,
                    format!("inode {inum} checksum does not match its contents"),
                );
            }

            if inode.is_dir() {
                state.directories.insert(inum);
            }

            // A deleted inode with links is a contradiction.
            // PR_1_SET_DTIME: the deletion time is cleared.
            if inode.links_count > 0 && inode.dtime != 0 {
                state.inode_fixes.push((report.problems.len(), inum, InodeFix::ClearDtime));
                report.push(
                    1,
                    "deleted-but-linked",
                    Severity::Fixable,
                    format!(
                        "inode {inum} has {} links but a deletion time of {}",
                        inode.links_count, inode.dtime
                    ),
                );
            }

            // Every reserved inode's blocks are walked and claimed, as
            // e2fsck's `check_blocks` does for each: the bad-block list
            // (inode 1), the user and group quota files (3, 4), the boot
            // loader (5), as well as the root, the journal and the resize
            // inode. Most own nothing; those that do must not have their
            // blocks freed by pass 5.
            let is_resize = inum == ino::RESIZE;

            // The inode's blocks, merged, so its clusters can be counted and
            // claimed once each.
            let mut own = BlockRuns::new(sb.blocks_count);
            let mut bad = Vec::new();
            let walk = fs
                .walk_blocks(&inode, |b| {
                    if b.physical == 0 || b.physical >= sb.blocks_count {
                        bad.push(b.physical);
                        return;
                    }
                    own.insert(b.physical, b.physical + 1);
                    // The resize inode is the one inode that shares blocks by
                    // design: its double indirect block belongs to it, but
                    // everything that block points at is the reserved group
                    // descriptor blocks, which pass 0 already claimed as
                    // metadata. Claim without collision detection so the
                    // shared blocks are not reported as owned twice, and the
                    // indirect block it really does own still gets counted.
                    if is_resize {
                        state.blocks.insert(b.physical, b.physical + 1);
                    } else {
                        state.claim(b.physical);
                    }
                })
                .await;

            // Clusters it owns (blocks without bigalloc), out-of-range ones
            // counted as one each as before.
            let mut counted = bad.len() as u64 + distinct_clusters(&own, bits);
            if !is_resize {
                state.claim_clusters(&own);
            }

            if let Err(e) = walk {
                report.push(
                    1,
                    "unwalkable-block-map",
                    Severity::Serious,
                    format!("inode {inum} block map could not be walked: {e}"),
                );
                // The blocks it owns past the failure were never claimed.
                state.blocks_complete = false;
                continue;
            }

            // `ext2fs_file_acl_block`: the high half counts only under 64bit.
            let file_acl = if sb.feature_incompat.contains(IncompatFeatures::SIXTY_FOUR_BIT) {
                inode.file_acl
            } else {
                inode.file_acl & 0xffff_ffff
            };
            if pass1_xattr_block(fs, report, state, inum, file_acl).await? {
                counted += 1;
            }

            for block in bad.iter().take(4) {
                report.push(
                    1,
                    "block-out-of-range",
                    Severity::Serious,
                    format!("inode {inum} claims block {block}, outside the filesystem"),
                );
            }

            // The checksum on every extent-tree node that lives in a block of
            // its own. Walking the tree does not touch these — the walk reads
            // the entries and never looks at the four bytes after them — so a
            // tail written where no other reader looks passes a walk and fails
            // the kernel (mkfs.ext4.rs#1, fio.ext4.rs#2).
            // An unreadable or nonsensical tree comes back as an error; the
            // walk above already said so, and saying it twice helps nobody.
            if let Ok(blocks) = fs.bad_extent_checksums(&inode, inum).await {
                for block in blocks.iter().take(4) {
                    report.push(
                        1,
                        "extent-csum",
                        Severity::Serious,
                        format!(
                            "inode {inum} extent block {block} checksum does not match its contents"
                        ),
                    );
                }
            }

            // i_blocks counts every block the inode owns, in 512-byte sectors.
            // The resize inode is the exception: it also counts the reserved
            // descriptor blocks it indexes but does not exclusively own.
            if inum != ino::RESIZE {
                let expect = counted * sectors_per_cluster;
                if inode.blocks != expect {
                    let unit = if bits > 0 { "clusters" } else { "blocks" };
                    // PR_1_BAD_I_BLOCKS: set to what the inode owns.
                    state.inode_fixes.push((report.problems.len(), inum, InodeFix::Blocks(expect)));
                    report.push(
                        1,
                        "i-blocks-wrong",
                        Severity::Fixable,
                        format!(
                            "inode {inum} i_blocks is {}, but it owns {counted} {unit} ({expect} sectors)",
                            inode.blocks
                        ),
                    );
                }
            }
        }
    }

    if !state.leftovers.is_empty() {
        report.push(
            1,
            "unwritten-inodes",
            Severity::Fixable,
            format!(
                "{} inode table entries that were never written hold old data",
                state.leftovers.len()
            ),
        );
    }

    // Every reference to a shared attribute block found, against the count
    // the block keeps (`PR_1_EXTATTR_REFCOUNT`).
    for (&block, refs) in &state.xattr_blocks {
        if let Some(on_disk) = refs.on_disk.filter(|&r| r != refs.seen) {
            if refs.csum_ok {
                state.refcount_fixes.push((report.problems.len(), block, refs.seen));
            }
            report.push(
                1,
                "xattr-refcount-wrong",
                Severity::Fixable,
                format!(
                    "extended attribute block {block} has reference count {on_disk}, should be {}",
                    refs.seen
                ),
            );
        }
    }

    for block in state.duplicates.iter().take(8).copied().collect::<Vec<_>>() {
        report.push(
            1,
            "duplicate-block",
            Severity::Serious,
            format!("block {block} is claimed more than once"),
        );
    }
    // Clusters two owners share, where their blocks did not collide.
    let shared: Vec<u64> = state
        .duplicate_clusters
        .iter()
        .copied()
        .filter(|&c| {
            let first = c << bits;
            state.duplicates.range(first..first + (1 << bits)).next().is_none()
        })
        .take(8)
        .collect();
    for cluster in shared {
        report.push(
            1,
            "duplicate-cluster",
            Severity::Serious,
            format!(
                "cluster {cluster} (blocks {}..{}) is claimed by more than one owner",
                cluster << bits,
                (cluster + 1) << bits
            ),
        );
    }

    Ok(())
}

/// Pass 2 — directory contents.
async fn pass2_directories<D: BlockDevice>(
    fs: &Filesystem<D>,
    report: &mut FsckReport,
    state: &mut ScanState,
) -> Result<()> {
    let sb = fs.superblock().clone();
    let filetype = sb
        .feature_incompat
        .contains(crate::features::IncompatFeatures::FILETYPE);

    let dirs: Vec<u32> = state.directories.iter().copied().collect();
    let block_size = sb.block_size() as u64;
    // Names a directory has given an ordinary entry, and where: a second is
    // a hard link to a directory (PR_2_LINK_DIR).
    let mut named_dirs: BTreeMap<u32, u32> = BTreeMap::new();
    let reserved_name = |inum: u32| {
        (inum < sb.first_ino && inum != ino::ROOT)
            || [sb.usr_quota_inum, sb.grp_quota_inum, sb.prj_quota_inum, sb.orphan_file_inum]
                .contains(&inum)
    };
    for dir_ino in dirs {
        let dir = fs.read_inode(dir_ino).await?;

        // The blocks the directory maps, in logical order: what e2fsck's
        // pass 2 reads (the dblist pass 1 built), not what `i_size` says. A
        // corrupt size neither hides names nor makes the walk endless.
        let mut mapped: Vec<(u64, u64)> = Vec::new();
        let mut walk_failed = false;
        if let Err(e) = fs
            .walk_blocks(&dir, |b| {
                if let Some(l) = b.logical {
                    mapped.push((l, b.physical));
                }
            })
            .await
        {
            report.push(
                2,
                "dir-block-unreadable",
                Severity::Serious,
                format!("directory {dir_ino} block map could not be walked: {e}"),
            );
            walk_failed = true;
        }
        mapped.sort_unstable();

        // PR_1_BAD_I_SIZE for a directory: a whole number of blocks, ending
        // with the last block it maps (up to `s_prealloc_dir_blocks` short).
        if let Some(&(last, _)) = mapped.last() {
            let want = (last + 1) * block_size;
            let nblock = dir.size / block_size;
            let bad = dir.size % block_size != 0
                || nblock > last + 1
                || (nblock < last + 1 && last + 1 - nblock > sb.prealloc_dir_blocks as u64);
            if bad && !walk_failed {
                state.dir_size_fixes.push((report.problems.len(), dir_ino, want));
                report.push(
                    1,
                    "dir-size-wrong",
                    Severity::Fixable,
                    format!("directory {dir_ino} i_size is {}, should be {want}", dir.size),
                );
            }
        }

        let mut entries = Vec::new();
        for &(logical, physical) in &mapped {
            if physical == 0 || physical >= sb.blocks_count {
                // Pass 1 reported it; there is nothing here to read.
                walk_failed = true;
                continue;
            }
            let buf = match fs.read_block(physical).await {
                Ok(b) => b,
                Err(e) => {
                    report.push(
                        2,
                        "dir-block-unreadable",
                        Severity::Serious,
                        format!("directory {dir_ino} block {logical}: {e}"),
                    );
                    walk_failed = true;
                    break;
                }
            };

            // A directory block's checksum, when the filesystem carries them:
            // a leaf's tail, else an htree node's dx_tail, in the order
            // ext2fs_dir_block_csum_verify tries them.
            if fs.has_metadata_csum() {
                let block_size = sb.block_size() as usize;
                let sums = match dirent::block_csum(&buf) {
                    Some(stored) => {
                        let limit = buf.len() - dirent::TAIL_LEN;
                        Some((
                            stored,
                            csum::dirent_csum(fs.csum_seed(), dir_ino, dir.generation, &buf[..limit]),
                        ))
                    }
                    None => htree::count_offset(&buf, block_size).and_then(|at| {
                        htree::csum(&buf, block_size, fs.csum_seed(), dir_ino, dir.generation, at)
                    }),
                };
                if let Some((stored, expect)) = sums {
                    if stored != expect {
                        report.push(
                            2,
                            "dir-block-csum",
                            Severity::Fixable,
                            format!(
                                "directory {dir_ino} block {logical} checksum is {stored:#010x}, computed {expect:#010x}"
                            ),
                        );
                    }
                }
            }

            match dirent::parse_block(&buf) {
                Ok(parsed) => entries.extend(
                    parsed
                        .into_iter()
                        .filter(|e| e.inode != 0 && !e.is_tail() && !e.name.is_empty()),
                ),
                Err(e) => {
                    report.push(
                        2,
                        "dir-block-malformed",
                        Severity::Serious,
                        format!("directory {dir_ino} block {logical}: {e}"),
                    );
                    walk_failed = true;
                }
            }
        }
        if walk_failed {
            // Names in the blocks not read are not counted, so no link count
            // may be set from what was (#42).
            state.names_complete = false;
            continue;
        }

        // "." and ".." must be the first two entries and must point where they
        // say. Everything above depends on it: pass 3 walks parents this way.
        match entries.first() {
            Some(e) if e.name == b"." => {
                if e.inode != dir_ino {
                    report.push(
                        2,
                        "dot-wrong",
                        Severity::Fixable,
                        format!("directory {dir_ino} has '.' pointing at inode {}", e.inode),
                    );
                }
            }
            _ => report.push(
                2,
                "dot-missing",
                Severity::Serious,
                format!("directory {dir_ino} has no '.' entry"),
            ),
        }
        match entries.get(1) {
            Some(e) if e.name == b".." => {
                state.parents.insert(dir_ino, e.inode);
            }
            _ => report.push(
                2,
                "dotdot-missing",
                Severity::Serious,
                format!("directory {dir_ino} has no '..' entry"),
            ),
        }

        let mut seen_names = BTreeSet::new();
        for entry in &entries {
            if entry.inode == 0 || entry.inode > sb.inodes_count {
                report.push(
                    2,
                    "entry-inode-out-of-range",
                    Severity::Serious,
                    format!(
                        "directory {dir_ino} entry '{}' points at inode {}, outside 1..={}",
                        entry.name_string(),
                        entry.inode,
                        sb.inodes_count
                    ),
                );
                continue;
            }
            if !seen_names.insert(entry.name.clone()) {
                // e2fsck removes the duplicate before counting
                // (PR_2_DUPLICATE_DIRENT); a count taken with it is wrong.
                state.names_complete = false;
                report.push(
                    2,
                    "duplicate-name",
                    Severity::Serious,
                    format!(
                        "directory {dir_ino} has more than one entry named '{}'",
                        entry.name_string()
                    ),
                );
            }
            // PR_2_BAD_INO: a reserved inode, a quota file or the orphan
            // file is never named by a directory. Not counted as a link.
            if reserved_name(entry.inode) && entry.name != b"." && entry.name != b".." {
                report.push(
                    2,
                    "entry-names-reserved-inode",
                    Severity::Serious,
                    format!(
                        "directory {dir_ino} entry '{}' names reserved inode {}",
                        entry.name_string(),
                        entry.inode
                    ),
                );
                continue;
            }
            // PR_2_INOREF_IN_UNUSED / PR_2_INOREF_BG_INO_UNINIT: a name for
            // an inode its descriptor says was never used. Pass 1 did not
            // read it, so nothing it owns was claimed: no count from this
            // scan may be trusted, and a repairing check restarts with the
            // descriptor corrected.
            if !state.inodes_in_use.contains(&entry.inode) {
                let group = (entry.inode - 1) / sb.inodes_per_group;
                let index = (entry.inode - 1) % sb.inodes_per_group;
                let hidden = fs.csum_scheme() != GroupDescCsum::None
                    && !state.whole_tables.contains(&group)
                    && fs.group_descs().get(group as usize).is_some_and(|d| {
                        d.flags & crate::structs::group_desc::bg_flags::INODE_UNINIT != 0
                            || index >= sb.inodes_per_group - d.itable_unused.min(sb.inodes_per_group)
                    });
                if hidden {
                    state.unused_refs.insert(group);
                    state.blocks_complete = false;
                    state.inodes_complete = false;
                    state.names_complete = false;
                    report.push(
                        2,
                        "entry-in-unused-inodes",
                        Severity::Fixable,
                        format!(
                            "directory {dir_ino} entry '{}' names inode {} in group {group}'s unused inodes",
                            entry.name_string(),
                            entry.inode
                        ),
                    );
                    continue;
                }
            }
            if !state.inodes_in_use.contains(&entry.inode) {
                state.leftovers_named |= state.leftovers.contains(&entry.inode);
                report.push(
                    2,
                    "entry-points-at-free-inode",
                    Severity::Serious,
                    format!(
                        "directory {dir_ino} entry '{}' points at inode {}, which is not in use",
                        entry.name_string(),
                        entry.inode
                    ),
                );
                continue;
            }

            // The file type byte must agree with the inode it names.
            if filetype && entry.file_type != file_type::UNKNOWN {
                let target = fs.read_inode(entry.inode).await?;
                let expect = match target.mode & mode::IFMT {
                    mode::IFREG => file_type::REG_FILE,
                    mode::IFDIR => file_type::DIR,
                    mode::IFCHR => file_type::CHRDEV,
                    mode::IFBLK => file_type::BLKDEV,
                    mode::IFIFO => file_type::FIFO,
                    mode::IFSOCK => file_type::SOCK,
                    mode::IFLNK => file_type::SYMLINK,
                    _ => file_type::UNKNOWN,
                };
                if expect != file_type::UNKNOWN && entry.file_type != expect {
                    report.push(
                        2,
                        "filetype-mismatch",
                        Severity::Fixable,
                        format!(
                            "directory {dir_ino} entry '{}' has file type {} but inode {} is type {expect}",
                            entry.name_string(),
                            entry.file_type,
                            entry.inode
                        ),
                    );
                }
            }

            // An ordinary name for a directory is an edge of the tree pass 3
            // walks. "." and ".." are claims the directory makes about
            // itself, and are checked against these edges, not walked.
            if entry.name != b"." && entry.name != b".." && state.directories.contains(&entry.inode) {
                // PR_2_LINK_DIR: a directory has one name. e2fsck clears the
                // second; here it is reported, not counted, and no link count
                // is set from a tree that has it.
                if let Some(first) = named_dirs.insert(entry.inode, dir_ino) {
                    named_dirs.insert(entry.inode, first);
                    state.names_complete = false;
                    report.push(
                        2,
                        "dir-hard-link",
                        Severity::Serious,
                        format!(
                            "directory {dir_ino} entry '{}' is a second name for directory {} (first in {first})",
                            entry.name_string(),
                            entry.inode
                        ),
                    );
                    continue;
                }
                state.children.entry(dir_ino).or_default().push(entry.inode);
            }

            // Every name is a link. "." and ".." count too, which is why a
            // directory's link count is two plus its subdirectories.
            *state.observed_links.entry(entry.inode).or_insert(0) += 1;
        }
    }

    Ok(())
}

/// Pass 3 — is every directory reachable from the root?
async fn pass3_connectivity<D: BlockDevice>(
    _fs: &Filesystem<D>,
    report: &mut FsckReport,
    state: &mut ScanState,
) -> Result<()> {
    if !state.directories.contains(&ino::ROOT) {
        report.push(
            3,
            "no-root-directory",
            Severity::Serious,
            "inode 2 is not a directory; the filesystem has no root".into(),
        );
        return Ok(());
    }

    let mut reached = BTreeSet::new();
    let mut queue = VecDeque::from([ino::ROOT]);
    reached.insert(ino::ROOT);

    while let Some(dir) = queue.pop_front() {
        for &child in state.children.get(&dir).into_iter().flatten() {
            if child != dir && reached.insert(child) {
                queue.push_back(child);
            }
        }
    }

    for &dir in &state.directories {
        if !reached.contains(&dir) {
            state.disconnected.insert(dir);
            report.push(
                3,
                "disconnected-directory",
                Severity::Serious,
                format!(
                    "directory {dir} is not reachable from the root; it belongs in lost+found"
                ),
            );
        }
    }

    // A ".." that does not name a directory that actually lists it.
    let mut listed_in: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for (&parent, kids) in &state.children {
        for &kid in kids {
            listed_in.entry(kid).or_default().push(parent);
        }
    }
    for (&dir, &claimed_parent) in &state.parents {
        if dir == ino::ROOT {
            if claimed_parent != ino::ROOT {
                report.push(
                    3,
                    "parent-mismatch",
                    Severity::Serious,
                    format!("root directory '..' points at inode {claimed_parent}"),
                );
            }
            continue;
        }
        if let Some(parents) = listed_in.get(&dir) {
            if !parents.contains(&claimed_parent) {
                let actual = parents[0];
                report.push(
                    3,
                    "parent-mismatch",
                    Severity::Serious,
                    format!("directory {dir} claims parent {claimed_parent} but is listed in {actual}"),
                );
            }
        }
    }

    Ok(())
}

/// Pass 4 — link counts.
///
/// Writes nothing: it returns the corrections, as (problem index, inode,
/// links), for the caller to make once it knows it may.
async fn pass4_link_counts<D: BlockDevice>(
    fs: &Filesystem<D>,
    report: &mut FsckReport,
    state: &mut ScanState,
    writes: bool,
) -> Result<Vec<(usize, u32, u16)>> {
    let mut fixes = Vec::new();
    let inodes: Vec<u32> = state.inodes_in_use.iter().copied().collect();

    let orphan_file = fs.superblock().orphan_file_inum;

    for inum in inodes {
        // Reserved inodes are not referenced by any name, so there is nothing
        // to compare them against.
        if inum < state.first_ino && inum != ino::ROOT {
            continue;
        }
        // Nor is the orphan file. It sits outside the directory tree by
        // design, reachable only through s_orphan_file_inum, so "no directory
        // entry refers to it" is its normal state rather than a fault.
        if orphan_file != 0 && inum == orphan_file {
            continue;
        }
        // Nor is the project quota file, which takes an ordinary inode
        // number (pass4.c skips `quota_type2inum(PRJQUOTA)`).
        let prj_quota = fs.superblock().prj_quota_inum;
        if prj_quota != 0 && inum == prj_quota {
            continue;
        }
        // A directory no name reaches is reported by pass 3; counting its
        // links down to the names it has left would make the loss permanent
        // (#42). e2fsck reconnects it first; this checker does not.
        if state.disconnected.contains(&inum) {
            continue;
        }
        let inode = fs.read_inode(inum).await?;
        let mut observed = state.observed_links.get(&inum).copied().unwrap_or(0);
        // A directory with more names than EXT2_LINK_MAX counts 1
        // (`dir_nlink`), as pass4.c sets `link_counted`.
        let isdir = state.directories.contains(&inum);
        if isdir && observed > EXT2_LINK_MAX {
            observed = 1;
        }

        if observed == 0 {
            report.push(
                4,
                "unreferenced-inode",
                Severity::Serious,
                format!(
                    "inode {inum} has {} links but no directory entry refers to it",
                    inode.links_count
                ),
            );
            continue;
        }

        if u32::from(inode.links_count) != observed {
            // A count that overflowed to 1 and could now be exact is put back
            // without calling it an error, and not at all when only reading
            // (PR_4_DIR_OVERFLOW_REF_COUNT).
            if isdir && observed > 1 && inode.flags & iflags::INDEX != 0 && inode.links_count == 1 {
                if writes {
                    fixes.push((report.problems.len(), inum, observed as u16));
                    report.push(
                        4,
                        "dir-link-overflow",
                        Severity::Fixable,
                        format!(
                            "directory inode {inum} ref count set to overflow but could be exact value {observed}"
                        ),
                    );
                }
                continue;
            }
            fixes.push((report.problems.len(), inum, u16::try_from(observed).unwrap_or(u16::MAX)));
            report.push(
                4,
                "link-count-wrong",
                Severity::Fixable,
                format!(
                    "inode {inum} link count is {}, but {observed} names refer to it",
                    inode.links_count
                ),
            );
        }
    }

    Ok(fixes)
}

/// Set bits `start..end` of a bitmap block, whole bytes where it can.
fn set_bits(bitmap: &mut [u8], start: u64, end: u64) {
    let end = end.min(bitmap.len() as u64 * 8);
    let mut bit = start;
    while bit < end {
        if bit % 8 == 0 && end - bit >= 8 {
            let bytes = ((end - bit) / 8) as usize;
            let at = (bit / 8) as usize;
            bitmap[at..at + bytes].fill(0xff);
            bit += bytes as u64 * 8;
        } else {
            bitmap[(bit / 8) as usize] |= 1 << (bit % 8);
            bit += 1;
        }
    }
}

/// The distinct clusters `runs` of blocks touch: its block count without
/// bigalloc.
fn distinct_clusters(runs: &BlockRuns, bits: u32) -> u64 {
    if bits == 0 {
        return runs.count();
    }
    let mut total = 0u64;
    let mut last: Option<u64> = None;
    for (s, e) in runs.within(0, u64::MAX) {
        let (lo, hi) = (s >> bits, (e - 1) >> bits);
        let lo = match last {
            Some(l) if lo <= l => l + 1,
            _ => lo,
        };
        if hi >= lo {
            total += hi - lo + 1;
        }
        last = Some(last.map_or(hi, |l| l.max(hi)));
    }
    total
}

/// Pass 5 — bitmaps and free counters.
async fn pass5_bitmaps<D: BlockDevice>(
    fs: &mut Filesystem<D>,
    report: &mut FsckReport,
    state: &mut ScanState,
    options: &FsckOptions,
) -> Result<()> {
    let sb = fs.superblock().clone();
    let block_size = sb.block_size() as usize;
    let mut total_free_blocks = 0u64;
    let mut total_free_inodes = 0u32;
    // What pass 1 could not see may not be freed (#42): with an incomplete
    // scan, a block absent from `state.blocks` may still be a file's, so the
    // block bitmap and every count taken from it are reported and left as
    // they are. The inode side the same, on its own flag.
    //
    // Nor is a bitmap written through a descriptor pointer pass 0 found
    // outside the filesystem, or onto a block something else also claims
    // (e2fsck relocates the one and clones the other first, PR_0_BB_NOT_GROUP,
    // PR_1_BB_CONFLICT): the write would land on the boot block or a file.
    // Checked for every group before the first write, so a bad pointer in
    // the last group does not leave the others rewritten and the descriptors
    // unflushed.
    let pointers_safe = !report.problems.iter().any(|p| p.code == "bad-desc-pointer")
        && fs.group_descs().iter().all(|d| {
            !state.duplicates.contains(&d.block_bitmap) && !state.duplicates.contains(&d.inode_bitmap)
        });
    let fix_blocks = options.writes() && state.blocks_complete && pointers_safe;
    let fix_inodes = options.writes() && state.inodes_complete && pointers_safe;
    let held = |fix: bool, what: String| {
        if options.writes() && !fix {
            format!("{what}; not repaired, as pass 1 could not see every block and inode in use")
        } else {
            what
        }
    };

    let bits = sb.cluster_bits();
    for group in 0..sb.group_count() {
        let first = fs.group_first_block(group);
        let in_group = fs.group_block_count(group) as u64;
        // A bit per cluster (#12); the group's clusters, the last short.
        let clusters_in_group = in_group.div_ceil(1 << bits);

        // What the block bitmap should say: a cluster is in use when any
        // of its blocks is. Bits past the group's last cluster (the last
        // group is short) and past clusters_per_group are set, as mke2fs
        // writes them.
        let mut expected = vec![0u8; block_size];
        for (s, e) in state.blocks.within(first, first + in_group) {
            set_bits(&mut expected, (s - first) >> bits, ((e - 1 - first) >> bits) + 1);
        }
        set_bits(&mut expected, clusters_in_group, block_size as u64 * 8);
        let used_clusters: u64 = expected
            .iter()
            .take((clusters_in_group as usize).div_ceil(8))
            .map(|b| b.count_ones() as u64)
            .sum::<u64>()
            - (clusters_in_group.div_ceil(8) * 8 - clusters_in_group);
        let free_blocks = (clusters_in_group - used_clusters) as u32;

        let actual = fs.read_block_bitmap(group).await?;
        if actual != expected {
            let fixed = fix_blocks;
            report.push_fixed(
                5,
                "block-bitmap-differs",
                Severity::Fixable,
                held(fixed, format!("group {group} block bitmap does not match the blocks in use")),
                fixed,
            );
            if fixed {
                // A computed bitmap that is wrong is written, and the group
                // is no longer BLOCK_UNINIT (PR_5_BLOCK_UNINIT): leaving the
                // flag would have the kernel compute the wrong one again.
                let desc = &mut fs.group_descs_mut()[group as usize];
                desc.flags &= !crate::structs::group_desc::bg_flags::BLOCK_UNINIT;
                let at = desc.block_bitmap;
                fs.write_block(at, &expected).await?;
            }
        }

        // What the inode bitmap should say.
        let mut expected_inodes = vec![0u8; block_size];
        let mut free_inodes = 0u32;
        let mut used_dirs = 0u32;
        for i in 0..sb.inodes_per_group as u64 {
            let inum = group * sb.inodes_per_group + i as u32 + 1;
            let used = inum <= sb.inodes_count && state.inodes_in_use.contains(&inum);
            if used {
                expected_inodes[(i / 8) as usize] |= 1 << (i % 8);
                if state.directories.contains(&inum) {
                    used_dirs += 1;
                }
            } else {
                free_inodes += 1;
            }
        }
        for bit in sb.inodes_per_group as usize..block_size * 8 {
            expected_inodes[bit / 8] |= 1 << (bit % 8);
        }

        let actual_inodes = fs.read_inode_bitmap(group).await?;
        if actual_inodes != expected_inodes {
            let fixed = fix_inodes;
            report.push_fixed(
                5,
                "inode-bitmap-differs",
                Severity::Fixable,
                held(fixed, format!("group {group} inode bitmap does not match the inodes in use")),
                fixed,
            );
            if fixed {
                // PR_5_INODE_UNINIT, as above.
                let desc = &mut fs.group_descs_mut()[group as usize];
                desc.flags &= !crate::structs::group_desc::bg_flags::INODE_UNINIT;
                let at = desc.inode_bitmap;
                fs.write_block(at, &expected_inodes).await?;
            }
        }

        // Counters in the descriptor.
        let desc = fs.group_descs()[group as usize];
        if desc.free_blocks_count != free_blocks {
            let fixed = fix_blocks;
            report.push_fixed(
                5,
                "group-free-blocks-wrong",
                Severity::Fixable,
                held(fixed, format!(
                    "group {group} free block count is {}, counted {free_blocks}",
                    desc.free_blocks_count
                )),
                fixed,
            );
        }
        if desc.free_inodes_count != free_inodes {
            let fixed = fix_inodes;
            report.push_fixed(
                5,
                "group-free-inodes-wrong",
                Severity::Fixable,
                held(fixed, format!(
                    "group {group} free inode count is {}, counted {free_inodes}",
                    desc.free_inodes_count
                )),
                fixed,
            );
        }
        if desc.used_dirs_count != used_dirs {
            let fixed = fix_inodes;
            report.push_fixed(
                5,
                "group-dir-count-wrong",
                Severity::Fixable,
                held(fixed, format!(
                    "group {group} directory count is {}, counted {used_dirs}",
                    desc.used_dirs_count
                )),
                fixed,
            );
        }

        if options.writes() {
            let seed = fs.csum_seed();
            let has_csum = fs.has_metadata_csum();
            let bb_len = (sb.clusters_per_group as usize).div_ceil(8);
            let ib_len = (sb.inodes_per_group as usize).div_ceil(8);
            let desc = &mut fs.group_descs_mut()[group as usize];
            // `write_bitmaps` stamps no bitmap checksum on an uninitialised
            // group: its bitmap is never written, and mke2fs leaves it 0.
            if fix_blocks {
                desc.free_blocks_count = free_blocks;
                if has_csum && !desc.block_uninit() {
                    desc.block_bitmap_csum = csum::bitmap_csum(seed, &expected[..bb_len]);
                }
            }
            if fix_inodes {
                desc.free_inodes_count = free_inodes;
                desc.used_dirs_count = used_dirs;
                if has_csum && !desc.inode_uninit() {
                    desc.inode_bitmap_csum =
                        csum::bitmap_csum(seed, &expected_inodes[..ib_len]);
                }
            }
        }

        // The superblock counts blocks.
        total_free_blocks += (free_blocks as u64) << bits;
        total_free_inodes += free_inodes;
    }

    // And the superblock's totals.
    if sb.free_blocks_count != total_free_blocks {
        let fixed = fix_blocks;
        report.push_fixed(
            5,
            "superblock-free-blocks-wrong",
            Severity::Fixable,
            held(fixed, format!(
                "superblock free block count is {}, counted {total_free_blocks}",
                sb.free_blocks_count
            )),
            fixed,
        );
        if fixed {
            fs.superblock_mut().free_blocks_count = total_free_blocks;
        }
    }
    if sb.free_inodes_count != total_free_inodes {
        let fixed = fix_inodes;
        report.push_fixed(
            5,
            "superblock-free-inodes-wrong",
            Severity::Fixable,
            held(fixed, format!(
                "superblock free inode count is {}, counted {total_free_inodes}",
                sb.free_inodes_count
            )),
            fixed,
        );
        if fixed {
            fs.superblock_mut().free_inodes_count = total_free_inodes;
        }
    }

    let _ = state.inodes_per_group;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::MemDevice;
    use crate::format::format;
    use crate::params::{Params, Profile};

    const MIB: u64 = 1024 * 1024;

    /// `BlockRuns` against a set of single blocks: membership, count, the
    /// overlap it reports on each insert, and range queries (#11).
    #[test]
    fn block_runs_match_a_set_of_blocks() {
        let len = 500u64;
        let mut runs = BlockRuns::new(len);
        let mut set = BTreeSet::new();
        let mut x = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..2000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let start = x % (len + 20);
            let end = start + (x >> 32) % 12;
            let overlap: BTreeSet<u64> = runs
                .insert(start, end)
                .into_iter()
                .flat_map(|(s, e)| s..e)
                .collect();
            let expect: BTreeSet<u64> =
                (start..end.min(len)).filter(|b| set.contains(b)).collect();
            assert_eq!(overlap, expect, "insert {start}..{end}");
            set.extend(start..end.min(len));
            assert_eq!(runs.count(), set.len() as u64);
            // Runs are disjoint and never touch: merging is complete.
            let mut last = None;
            for (&s, &e) in &runs.runs {
                assert!(s < e);
                if let Some(l) = last {
                    assert!(l < s, "runs touch at {s}");
                }
                last = Some(e);
            }
        }
        for b in 0..len + 10 {
            assert_eq!(runs.contains(b), set.contains(&b), "block {b}");
        }
        for (a, z) in [(0, len), (17, 18), (100, 333), (499, 600), (250, 250)] {
            let got: Vec<u64> = runs.within(a, z).flat_map(|(s, e)| s..e).collect();
            let want: Vec<u64> = set.range(a..z.max(a)).copied().collect();
            assert_eq!(got, want, "within {a}..{z}");
        }
    }

    #[test]
    fn set_bits_sets_exactly_the_range() {
        for (start, end) in [(0, 0), (0, 64), (3, 5), (5, 29), (8, 16), (7, 57), (60, 200)] {
            let mut bitmap = vec![0u8; 8];
            set_bits(&mut bitmap, start, end);
            for bit in 0..64u64 {
                let set = bitmap[(bit / 8) as usize] & (1 << (bit % 8)) != 0;
                assert_eq!(set, bit >= start && bit < end, "{start}..{end} bit {bit}");
            }
        }
    }

    async fn formatted(profile: Profile, size: u64) -> MemDevice {
        let dev = MemDevice::new(size);
        let params = Params::new(profile)
            .uuid(*b"0123456789abcdef")
            .mkfs_time(1_700_000_000);
        format(&dev, &params).await.unwrap();
        dev
    }

    fn describe(report: &FsckReport) -> String {
        report
            .problems
            .iter()
            .map(|p| format!("[pass {} {}] {}", p.pass, p.code, p.message))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The same statement on a medium that does not read back as zeros.
    ///
    /// A group flagged `BLOCK_UNINIT` or `INODE_UNINIT` has no bitmap written
    /// to it, so on a fresh device the difference between "wrote zeros" and
    /// "wrote nothing" is invisible — every byte reads as zero either way, and
    /// a test on a blank device cannot tell the two apart. Fill the device
    /// first and it can: whatever was there stays there, and a reader that
    /// trusts those blocks instead of the flag sees a bitmap full of ones.
    #[tokio::test]
    async fn a_dirty_medium_formats_just_as_clean() {
        for profile in [Profile::Ext2, Profile::Ext3, Profile::Ext4] {
            for size in [16 * MIB, 64 * MIB] {
                let dev = MemDevice::new(size);
                dev.write_at(0, &vec![0xffu8; size as usize]).await.unwrap();
                let params = Params::new(profile)
                    .uuid(*b"0123456789abcdef")
                    .mkfs_time(1_700_000_000);
                format(&dev, &params).await.unwrap();

                let report = check(dev, &FsckOptions::check_only().force(true)).await.unwrap();
                assert!(
                    report.is_clean(),
                    "{} at {size} bytes on a dirty medium:\n{}",
                    profile.name(),
                    describe(&report)
                );
            }
        }
    }

    /// The strongest statement this crate can make about itself: what the
    /// formatter writes, the checker finds nothing wrong with.
    #[tokio::test]
    async fn a_freshly_formatted_filesystem_is_clean() {
        for profile in [Profile::Ext2, Profile::Ext3, Profile::Ext4] {
            for size in [16 * MIB, 64 * MIB, 256 * MIB] {
                let dev = formatted(profile, size).await;
                let report = check(dev, &FsckOptions::check_only().force(true)).await.unwrap();
                assert!(
                    report.is_clean(),
                    "{} at {size} bytes:\n{}",
                    profile.name(),
                    describe(&report)
                );
                assert_eq!(report.exit_code(), 0);
                assert_eq!(report.directories, 2, "root and lost+found");

                // Ten reserved inodes plus lost+found, and on ext4 the orphan
                // file as well. Only the ext4 profile asks for orphan_file —
                // ext3 has a journal but mke2fs.conf does not give it one.
                let expect = if profile == Profile::Ext4 { 12 } else { 11 };
                assert_eq!(
                    report.inodes_used,
                    expect,
                    "{} at {size} bytes",
                    profile.name()
                );
            }
        }
    }

    /// The block count real `e2fsck` reports for the golden 64 MiB
    /// journal-less ext4 reference is 5417/65536. Ours must agree exactly:
    /// the same blocks, counted the same way.
    #[tokio::test]
    async fn counts_match_the_golden_reference() {
        let dev = MemDevice::new(64 * MIB);
        let params = Params::new(Profile::Ext4)
            .no_journal()
            .uuid(*b"0123456789abcdef")
            .mkfs_time(1_700_000_000);
        format(&dev, &params).await.unwrap();

        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert_eq!(report.blocks_count, 65536);
        assert_eq!(report.inodes_count, 16384);
        assert_eq!(report.blocks_used, 5417);
        assert_eq!(report.inodes_used, 11);
    }

    /// A journalled ext4 filesystem costs 4096 blocks of journal and a further
    /// 32 for the orphan file, and both are accounted the same way.
    #[tokio::test]
    async fn a_journal_and_orphan_file_are_counted_too() {
        let dev = formatted(Profile::Ext4, 64 * MIB).await;
        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(report.is_clean(), "{}", describe(&report));
        assert_eq!(report.blocks_used, 5417 + 4096 + 32);
        assert_eq!(report.inodes_used, 12);
    }

    /// The orphan file lives outside the directory tree, so pass 4 must not
    /// call it unreferenced — the fault it would otherwise report on every
    /// journalled ext4 filesystem in existence.
    #[tokio::test]
    async fn the_orphan_file_is_not_an_unreferenced_inode() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        let fs = Filesystem::open(&dev).await.unwrap();
        let orphan = fs.superblock().orphan_file_inum;
        assert_ne!(orphan, 0, "ext4 should carry an orphan file");

        let inode = fs.read_inode(orphan).await.unwrap();
        assert!(inode.is_reg());
        assert_eq!(inode.links_count, 1);
        assert!(inode.size > 0);

        // And no directory names it.
        let root = fs.read_inode(ino::ROOT).await.unwrap();
        let names = fs.read_dir(&root).await.unwrap();
        assert!(names.iter().all(|e| e.inode != orphan));

        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(report.is_clean(), "{}", describe(&report));
    }

    /// #32: an orphan file block with no magic, and one with a stale
    /// checksum, are what the kernel refuses at mount. A read-only check
    /// finds both and writes nothing; a repair rewrites them empty, and the
    /// next check is clean. No orphans are pending, so the orphan stage never
    /// runs: this is the full check's own read of the blocks.
    #[tokio::test]
    async fn a_corrupt_orphan_file_block_is_found_and_rewritten() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        let fs = Filesystem::open(&dev).await.unwrap();
        let file = fs.read_inode(fs.superblock().orphan_file_inum).await.unwrap();
        let mut blocks = Vec::new();
        fs.walk_blocks(&file, |b| {
            if b.logical.is_some() {
                blocks.push(b.physical);
            }
        })
        .await
        .unwrap();
        assert!(fs.has_metadata_csum());
        assert!(blocks.len() >= 2, "orphan file blocks: {blocks:?}");
        let tail = fs.block_size() as usize - orphan::ORPHAN_TAIL_LEN;
        let (no_magic, bad_csum) = (blocks[0], blocks[1]);
        let mut buf = fs.read_block(no_magic).await.unwrap();
        put_u32(&mut buf, tail, 0);
        fs.write_block(no_magic, &buf).await.unwrap();
        let mut buf = fs.read_block(bad_csum).await.unwrap();
        put_u32(&mut buf, 0, 12); // a slot changed without restamping
        fs.write_block(bad_csum, &buf).await.unwrap();
        drop(fs);
        async fn image(dev: &MemDevice) -> Vec<u8> {
            let mut all = vec![0u8; 16 * MIB as usize];
            dev.read_at(0, &mut all).await.unwrap();
            all
        }
        let before = image(&dev).await;

        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        let codes: Vec<_> = report.problems.iter().map(|p| p.code).collect();
        assert!(codes.contains(&"orphan-file-block-magic"), "{}", describe(&report));
        assert!(codes.contains(&"orphan-file-block-csum"), "{}", describe(&report));
        assert_eq!(report.exit_code(), 4);
        assert!(image(&dev).await == before, "a read-only check wrote");

        let report = check(&dev, &FsckOptions::repair().force(true)).await.unwrap();
        assert_eq!(report.exit_code(), 1, "{}", describe(&report));
        let fs = Filesystem::open(&dev).await.unwrap();
        for b in [no_magic, bad_csum] {
            let buf = fs.read_block(b).await.unwrap();
            assert_eq!(get_u32(&buf, tail), orphan::ORPHAN_BLOCK_MAGIC);
            assert!(buf[..tail].iter().all(|&x| x == 0));
        }
        drop(fs);
        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(report.is_clean(), "{}", describe(&report));
    }

    /// Give root and lost+found one extended-attribute block between them, as
    /// `mkfs.ext4 -d` shares a block between inodes with identical
    /// attributes: the block is marked in use once, and each inode counts it
    /// in its own `i_blocks` (#25). `edit` may spoil the block or the inodes
    /// before they are written. Returns the block.
    async fn share_an_xattr_block(
        dev: &MemDevice,
        refcount: u32,
        edit: impl FnOnce(&mut Vec<u8>, &mut Inode, &mut Inode),
    ) -> u64 {
        let mut fs = Filesystem::open(dev).await.unwrap();
        let sectors = fs.block_size() as u64 / 512;

        // The highest free block in group 0.
        let mut bitmap = fs.read_block_bitmap(0).await.unwrap();
        let first = fs.group_first_block(0);
        let index = (0..fs.group_block_count(0) as u64)
            .rev()
            .find(|&i| !Filesystem::<&MemDevice>::test_bit(&bitmap, i))
            .expect("a free block in group 0");
        let block = first + index;

        let mut buf = xattr::write_block_xattrs(
            fs.block_size() as usize,
            &[
                xattr::Xattr::new("security.selinux", vec![b's'; 300]),
                xattr::Xattr::new("system.posix_acl_access", vec![2u8; 200]),
            ],
        )
        .unwrap();
        crate::bytes::put_u32(&mut buf, xattr::block_off::H_REFCOUNT, refcount);
        if fs.has_metadata_csum() {
            xattr::stamp_block_csum(&mut buf, fs.csum_seed(), block);
        }

        let mut root = fs.read_inode(ino::ROOT).await.unwrap();
        let mut lost = fs.read_inode(ino::ROOT + 9).await.unwrap();
        for inode in [&mut root, &mut lost] {
            inode.file_acl = block;
            inode.blocks += sectors;
        }
        edit(&mut buf, &mut root, &mut lost);
        fs.write_block(block, &buf).await.unwrap();
        fs.write_inode(ino::ROOT, &root).await.unwrap();
        fs.write_inode(ino::ROOT + 9, &lost).await.unwrap();

        Filesystem::<&MemDevice>::set_bit(&mut bitmap, index, true);
        let mut desc = fs.group_descs()[0];
        fs.write_block(desc.block_bitmap, &bitmap).await.unwrap();
        fs.stamp_bitmap_csum(&mut desc, &bitmap, true);
        desc.free_blocks_count -= 1;
        fs.group_descs_mut()[0] = desc;
        fs.flush_group_descs().await.unwrap();
        fs.superblock_mut().free_blocks_count -= 1;
        fs.flush_superblock().await.unwrap();
        block
    }

    fn codes(report: &FsckReport) -> Vec<&'static str> {
        report.problems.iter().map(|p| p.code).collect()
    }

    /// #25: inodes whose attributes spill into a block of their own own that
    /// block. Counted in each sharer's `i_blocks`, in use once in the bitmap.
    #[tokio::test]
    async fn a_shared_xattr_block_is_counted_and_in_use_once() {
        for profile in [Profile::Ext2, Profile::Ext4] {
            let dev = formatted(profile, 16 * MIB).await;
            let before = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
            share_an_xattr_block(&dev, 2, |_, _, _| {}).await;
            let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
            assert!(report.is_clean(), "{}:\n{}", profile.name(), describe(&report));
            assert_eq!(report.blocks_used, before.blocks_used + 1);
        }
    }

    /// An inode that does not count its attribute block is `i-blocks-wrong`.
    #[tokio::test]
    async fn an_uncounted_xattr_block_is_i_blocks_wrong() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        share_an_xattr_block(&dev, 2, |_, root, _| root.blocks -= 2).await;
        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert_eq!(codes(&report), ["i-blocks-wrong"], "{}", describe(&report));
    }

    /// A reference count that disagrees with the inodes found pointing at the
    /// block is `PR_1_EXTATTR_REFCOUNT`.
    #[tokio::test]
    async fn a_wrong_xattr_refcount_is_found() {
        for refcount in [1, 3] {
            let dev = formatted(Profile::Ext4, 16 * MIB).await;
            let block = share_an_xattr_block(&dev, refcount, |_, _, _| {}).await;
            let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
            assert_eq!(codes(&report), ["xattr-refcount-wrong"], "{}", describe(&report));
            assert_eq!(
                report.problems[0].message,
                format!("extended attribute block {block} has reference count {refcount}, should be 2")
            );
        }
    }

    /// A block that is not an attribute block, or whose checksum is wrong.
    #[tokio::test]
    async fn a_bad_xattr_block_is_found() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        share_an_xattr_block(&dev, 2, |buf, _, _| buf[0] ^= 1).await;
        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert_eq!(codes(&report), ["xattr-block-bad"], "{}", describe(&report));

        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        share_an_xattr_block(&dev, 2, |buf, _, _| buf[100] ^= 1).await;
        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert_eq!(codes(&report), ["xattr-block-csum"], "{}", describe(&report));

        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        share_an_xattr_block(&dev, 2, |_, _, lost| lost.file_acl = 0xffff_fff0).await;
        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(
            codes(&report).contains(&"xattr-block-out-of-range"),
            "{}",
            describe(&report)
        );
    }

    #[tokio::test]
    async fn notices_a_wrong_free_block_count() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        let mut fs = Filesystem::open(dev).await.unwrap();
        fs.superblock_mut().free_blocks_count = 42;
        fs.flush_superblock().await.unwrap();

        let dev = fs.into_device();
        let report = check(dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(report
            .problems
            .iter()
            .any(|p| p.code == "superblock-free-blocks-wrong"));
        assert_eq!(report.exit_code(), 4, "reported but not fixed");
    }

    #[tokio::test]
    async fn repairs_a_wrong_free_block_count() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        let mut fs = Filesystem::open(dev).await.unwrap();
        let real = fs.superblock().free_blocks_count;
        fs.superblock_mut().free_blocks_count = 42;
        fs.flush_superblock().await.unwrap();
        let dev = fs.into_device();

        let report = check(&dev, &FsckOptions::repair()).await.unwrap();
        assert!(report.repaired_anything());
        assert_eq!(report.exit_code(), 1, "corrected");

        // And a second pass finds nothing left to do.
        let again = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(again.is_clean(), "after repair:\n{}", describe(&again));

        let fs = Filesystem::open(&dev).await.unwrap();
        assert_eq!(fs.superblock().free_blocks_count, real);
    }

    #[tokio::test]
    async fn notices_and_repairs_a_corrupted_block_bitmap() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        let fs = Filesystem::open(&dev).await.unwrap();
        let desc = fs.group_descs()[0];
        // Scribble over the bitmap: claim a swathe of blocks nothing owns.
        let mut bitmap = fs.read_block_bitmap(0).await.unwrap();
        for byte in bitmap.iter_mut().skip(200).take(20) {
            *byte = 0xff;
        }
        fs.write_block(desc.block_bitmap, &bitmap).await.unwrap();

        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(
            report
                .problems
                .iter()
                .any(|p| p.code == "block-bitmap-differs"),
            "{}",
            describe(&report)
        );

        let report = check(&dev, &FsckOptions::repair()).await.unwrap();
        assert!(report.repaired_anything());
        let again = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(again.is_clean(), "after repair:\n{}", describe(&again));
    }

    #[tokio::test]
    async fn notices_and_repairs_a_wrong_link_count() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        let fs = Filesystem::open(&dev).await.unwrap();
        let mut root = fs.read_inode(ino::ROOT).await.unwrap();
        root.links_count = 99;
        fs.write_inode(ino::ROOT, &root).await.unwrap();

        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(
            report.problems.iter().any(|p| p.code == "link-count-wrong"),
            "{}",
            describe(&report)
        );

        check(&dev, &FsckOptions::repair()).await.unwrap();
        let fs = Filesystem::open(&dev).await.unwrap();
        let root = fs.read_inode(ino::ROOT).await.unwrap();
        assert_eq!(root.links_count, 3);

        let again = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(again.is_clean(), "after repair:\n{}", describe(&again));
    }

    #[tokio::test]
    async fn notices_a_corrupted_group_descriptor_checksum() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        let mut fs = Filesystem::open(&dev).await.unwrap();
        fs.group_descs_mut()[0].checksum ^= 0xffff;
        // Write the table without re-stamping, which flush would do.
        let sb = fs.superblock().clone();
        let desc_size = sb.desc_size() as usize;
        let mut raw = vec![0u8; sb.gdt_blocks() as usize * sb.block_size() as usize];
        for (g, d) in fs.group_descs().iter().enumerate() {
            d.encode_into(&mut raw[g * desc_size..], desc_size);
        }
        let gdt_block = if sb.block_size() == 1024 { 2 } else { 1 };
        fs.write_block(gdt_block, &raw).await.unwrap();

        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(
            report.problems.iter().any(|p| p.code == "group-desc-csum"),
            "{}",
            describe(&report)
        );
    }

    #[tokio::test]
    async fn a_device_that_is_not_a_filesystem_is_refused() {
        let dev = MemDevice::new(4 * MIB);
        assert!(check(dev, &FsckOptions::check_only().force(true)).await.is_err());
    }

    async fn edit_superblock(dev: &MemDevice, edit: impl FnOnce(&mut Superblock)) {
        let mut fs = Filesystem::open(dev).await.unwrap();
        edit(fs.superblock_mut());
        fs.flush_superblock().await.unwrap();
    }

    /// #6: a clean filesystem that is not due is skipped unless forced, as
    /// `e2fsck` does, and the skip really does skip — a problem only the
    /// passes can find goes unseen until `-f`.
    #[tokio::test]
    async fn a_clean_filesystem_is_skipped_unless_forced() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        let fs = Filesystem::open(&dev).await.unwrap();
        let mut root = fs.read_inode(ino::ROOT).await.unwrap();
        root.links_count = 99;
        fs.write_inode(ino::ROOT, &root).await.unwrap();

        let report = check(&dev, &FsckOptions::check_only()).await.unwrap();
        assert_eq!(report.scope, CheckScope::Skipped { next_check: None });
        assert!(report.skipped() && report.is_clean());
        assert_eq!(report.exit_code(), 0);
        assert_eq!(report.directories, 0, "no pass ran");
        let sb = fs.superblock();
        assert_eq!(report.inodes_used, sb.inodes_count - sb.free_inodes_count);
        assert_eq!(report.blocks_used, sb.blocks_count - sb.free_blocks_count);

        let forced = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert_eq!(forced.scope, CheckScope::Forced);
        assert!(forced.problems.iter().any(|p| p.code == "link-count-wrong"));
    }

    /// Each of `e2fsck`'s reasons to check, plus this checker's two, makes a
    /// clean-looking filesystem due, with `e2fsck`'s wording.
    #[tokio::test]
    async fn a_check_falls_due_for_each_reason() {
        let now = unix_now();
        type Edit = Box<dyn FnOnce(&mut Superblock)>;
        let cases: Vec<(&str, Edit)> = vec![
            ("was not cleanly unmounted", Box::new(|sb| sb.state = 0)),
            (
                "contains a file system with errors",
                Box::new(|sb| sb.state |= state::ERROR_FS),
            ),
            // Pass 0 finds this, and anything pass 0 finds forces the check.
            (
                "contains a file system with errors",
                Box::new(|sb| sb.journal_inum = 0),
            ),
            (
                "needs journal recovery",
                Box::new(|sb| sb.feature_incompat |= IncompatFeatures::RECOVER),
            ),
            ("has orphan inodes to release", Box::new(|sb| sb.last_orphan = 12)),
            (
                "has been mounted 20 times without being checked",
                Box::new(|sb| {
                    sb.max_mnt_count = 20;
                    sb.mnt_count = 20;
                }),
            ),
            (
                "has filesystem last checked time in the future",
                Box::new(move |sb| {
                    sb.checkinterval = 3600;
                    sb.lastcheck = now + 3 * 86_400;
                }),
            ),
            (
                "has gone 10 days without being checked",
                Box::new(move |sb| {
                    sb.checkinterval = 86_400;
                    sb.lastcheck = now - 10 * 86_400 - 60;
                }),
            ),
        ];
        for (reason, edit) in cases {
            let dev = formatted(Profile::Ext4, 16 * MIB).await;
            edit_superblock(&dev, edit).await;
            let report = check(&dev, &FsckOptions::check_only()).await.unwrap();
            assert_eq!(report.scope, CheckScope::Due(reason.into()));
        }
    }

    /// A last-check time less than a day ahead is `e2fsck`'s time fudge: a
    /// clock kept in local time, not a reason to check.
    #[tokio::test]
    async fn a_last_check_a_few_hours_ahead_is_not_a_reason() {
        let now = unix_now();
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        edit_superblock(&dev, |sb| {
            sb.checkinterval = 7 * 86_400;
            sb.lastcheck = now + 5 * 3600;
        })
        .await;
        let report = check(&dev, &FsckOptions::check_only()).await.unwrap();
        assert!(report.skipped(), "{:?}", report.scope);
    }

    /// Close to the mount limit, the skip says how close, as `e2fsck` does.
    #[tokio::test]
    async fn a_skip_counts_down_the_last_five_mounts() {
        for (mounts, next) in [(10, None), (17, Some(3)), (19, Some(1))] {
            let dev = formatted(Profile::Ext4, 16 * MIB).await;
            edit_superblock(&dev, |sb| {
                sb.max_mnt_count = 20;
                sb.mnt_count = mounts;
            })
            .await;
            let report = check(&dev, &FsckOptions::check_only()).await.unwrap();
            assert_eq!(report.scope, CheckScope::Skipped { next_check: next });
        }
    }

    /// The backup comparison runs only when repairing, as in `e2fsck`.
    #[tokio::test]
    async fn a_backup_that_differs_forces_a_repairing_check() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        edit_superblock(&dev, |sb| {
            sb.feature_compat |= CompatFeatures::DIR_PREALLOC;
        })
        .await;
        let report = check(&dev, &FsckOptions::check_only()).await.unwrap();
        assert!(report.skipped(), "{:?}", report.scope);

        let repairing = FsckOptions {
            repair: true,
            ..FsckOptions::default()
        };
        let report = check(&dev, &repairing).await.unwrap();
        assert_eq!(
            report.scope,
            CheckScope::Due("primary superblock features different from backup".into())
        );
    }

    /// A repairing check records itself the way `e2fsck` does — valid,
    /// mount count zero, last check now — so the next run skips; and marking
    /// an uncleanly unmounted filesystem clean is a correction (exit 1).
    #[tokio::test]
    async fn a_repairing_check_marks_the_filesystem_checked() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        edit_superblock(&dev, |sb| {
            sb.state = 0;
            sb.max_mnt_count = 20;
            sb.mnt_count = 5;
            sb.lastcheck = 0;
        })
        .await;
        let repairing = FsckOptions {
            repair: true,
            ..FsckOptions::default()
        };
        let report = check(&dev, &repairing).await.unwrap();
        assert_eq!(report.scope, CheckScope::Due("was not cleanly unmounted".into()));
        assert_eq!(report.exit_code(), 1, "{}", describe(&report));

        let fs = Filesystem::open(&dev).await.unwrap();
        let sb = fs.superblock();
        assert_eq!(sb.state, state::VALID_FS);
        assert_eq!(sb.mnt_count, 0);
        assert!(sb.lastcheck + 60 >= unix_now());

        let again = check(&dev, &FsckOptions::check_only()).await.unwrap();
        assert!(again.skipped(), "{:?}", again.scope);
    }

    /// Skipping while repairing brings the superblock's free counts into line
    /// with the descriptors, as `e2fsck` does, and does not call it a repair.
    /// A read-only skip leaves them alone.
    #[tokio::test]
    async fn a_repairing_skip_updates_the_free_counts() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        let real = Filesystem::open(&dev).await.unwrap().superblock().free_blocks_count;
        edit_superblock(&dev, |sb| sb.free_blocks_count = 42).await;

        let report = check(&dev, &FsckOptions::check_only()).await.unwrap();
        assert!(report.skipped());
        let fs = Filesystem::open(&dev).await.unwrap();
        assert_eq!(fs.superblock().free_blocks_count, 42);

        let repairing = FsckOptions {
            repair: true,
            ..FsckOptions::default()
        };
        let report = check(&dev, &repairing).await.unwrap();
        assert!(report.skipped());
        assert_eq!(report.exit_code(), 0);
        let fs = Filesystem::open(&dev).await.unwrap();
        assert_eq!(fs.superblock().free_blocks_count, real);
    }

    /// `e2fsck -p` repairs a wrong link count and the free counts on its own,
    /// and like `-y` exits 1 for it.
    #[tokio::test]
    async fn preening_repairs_what_e2fsck_preens() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        let fs = Filesystem::open(&dev).await.unwrap();
        let mut root = fs.read_inode(ino::ROOT).await.unwrap();
        root.links_count = 99;
        fs.write_inode(ino::ROOT, &root).await.unwrap();
        drop(fs);
        edit_superblock(&dev, |sb| sb.free_blocks_count -= 7).await;

        let report = check(&dev, &FsckOptions::preen().force(true)).await.unwrap();
        assert!(!report.preen_halted, "{}", describe(&report));
        assert_eq!(report.exit_code(), 1, "{}", describe(&report));
        assert_eq!(report.unfixed().count(), 0, "{}", describe(&report));

        let fs = Filesystem::open(&dev).await.unwrap();
        assert_eq!(fs.read_inode(ino::ROOT).await.unwrap().links_count, 3);
        let again = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(again.is_clean(), "after preen:\n{}", describe(&again));
    }

    /// A finding `e2fsck -p` may not repair stops the check before anything
    /// is written — not even the link count it could have fixed — and marks
    /// the filesystem as having errors, so the next preen checks it again.
    #[tokio::test]
    async fn preening_stops_on_what_needs_a_person() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        let fs = Filesystem::open(&dev).await.unwrap();
        let mut root = fs.read_inode(ino::ROOT).await.unwrap();
        root.links_count = 99;
        fs.write_inode(ino::ROOT, &root).await.unwrap();
        // What real `e2fsck -p` halts on (1.47.3): an extent past the end of
        // the filesystem — lost+found's first extent start, i_block[5]. A
        // descriptor checksum used to stand in here; e2fsck preens that (#18).
        let mut lf = fs.read_inode(11 /* lost+found */).await.unwrap();
        lf.block[20..24].copy_from_slice(&9_999_999u32.to_le_bytes());
        fs.write_inode(11 /* lost+found */, &lf).await.unwrap();
        drop(fs);

        let report = check(&dev, &FsckOptions::preen().force(true)).await.unwrap();
        assert!(report.preen_halted, "{}", describe(&report));
        assert_eq!(report.exit_code(), 4);
        assert!(!report.repaired_anything(), "{}", describe(&report));

        let fs = Filesystem::open(&dev).await.unwrap();
        assert_eq!(fs.read_inode(ino::ROOT).await.unwrap().links_count, 99);
        assert_ne!(fs.superblock().state & state::ERROR_FS, 0);
        drop(fs);

        let again = check(&dev, &FsckOptions::preen()).await.unwrap();
        assert_eq!(
            again.scope,
            CheckScope::Due("contains a file system with errors".into())
        );
        assert!(again.preen_halted);
    }

    /// A clean filesystem is skipped by `-p` as by `-n` and `-y`.
    #[tokio::test]
    async fn preening_skips_a_clean_filesystem() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        let report = check(&dev, &FsckOptions::preen()).await.unwrap();
        assert!(report.skipped(), "{:?}", report.scope);
        assert_eq!(report.exit_code(), 0);
    }

    #[tokio::test]
    async fn exit_codes_follow_e2fsck() {
        let clean = FsckReport::default();
        assert_eq!(clean.exit_code(), 0);

        let mut corrected = FsckReport::default();
        corrected.push_fixed(5, "x", Severity::Fixable, "fixed".into(), true);
        assert_eq!(corrected.exit_code(), 1);

        let mut uncorrected = FsckReport::default();
        uncorrected.push(1, "y", Severity::Serious, "left alone".into());
        assert_eq!(uncorrected.exit_code(), 4);
    }

    /// Edit the first block of directory `dir` and restamp its checksum.
    async fn edit_dir_block(dev: &MemDevice, dir: u32, edit: impl FnOnce(&mut Vec<u8>)) {
        let fs = Filesystem::open(dev).await.unwrap();
        let inode = fs.read_inode(dir).await.unwrap();
        let block = fs.resolve_block(&inode, 0).await.unwrap().unwrap();
        let mut buf = fs.read_block(block).await.unwrap();
        edit(&mut buf);
        if fs.has_metadata_csum() {
            fs.stamp_dir_block(&mut buf, dir, inode.generation);
        }
        fs.write_block(block, &buf).await.unwrap();
    }

    const LOST_FOUND: u32 = ino::ROOT + 9;

    /// #42 `2f81571e62c4`: a directory whose name is gone from its parent is
    /// not reached through its own "..". It is disconnected, its link count
    /// is not lowered to the names it has left, and a repair does not mark
    /// the filesystem clean.
    #[tokio::test]
    async fn a_directory_with_no_name_is_disconnected_and_its_links_kept() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        edit_dir_block(&dev, ino::ROOT, |buf| {
            let at = buf
                .windows(10)
                .position(|w| w == b"lost+found")
                .expect("lost+found in the root");
            // The entry's inode field, 8 bytes before its name: a removed name.
            put_u32(buf, at - 8, 0);
        })
        .await;

        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert_eq!(codes(&report), ["disconnected-directory"], "{}", describe(&report));

        let report = check(&dev, &FsckOptions::repair().force(true)).await.unwrap();
        assert_eq!(report.exit_code(), 4, "{}", describe(&report));
        let fs = Filesystem::open(&dev).await.unwrap();
        assert_eq!(fs.read_inode(LOST_FOUND).await.unwrap().links_count, 2);
        assert_eq!(fs.superblock().state & state::VALID_FS, 0);
    }

    /// #42 `2f81571e62c4`: a ".." that names a directory other than the one
    /// listing it is found (it could not be before: the tree was built from
    /// ".." itself).
    #[tokio::test]
    async fn a_dotdot_naming_the_wrong_parent_is_found() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        // lost+found's ".." is its second entry, after a 12-byte ".".
        edit_dir_block(&dev, LOST_FOUND, |buf| {
            assert_eq!(&buf[12 + 8..12 + 10], b"..");
            put_u32(buf, 12, LOST_FOUND);
        })
        .await;
        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(
            report.problems.iter().any(|p| p.code == "parent-mismatch"
                && p.message == format!("directory {LOST_FOUND} claims parent {LOST_FOUND} but is listed in 2")),
            "{}",
            describe(&report)
        );
        assert!(!codes(&report).contains(&"disconnected-directory"), "{}", describe(&report));
    }

    /// #42 `f771adccb6ac`: a block map that cannot be walked leaves the scan
    /// incomplete, and a repair then frees none of the blocks it could not
    /// see: the bitmap and the free counts stay as they were.
    #[tokio::test]
    async fn a_failed_map_walk_frees_nothing_in_repair() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        let fs = Filesystem::open(&dev).await.unwrap();
        let mut inode = fs.read_inode(LOST_FOUND).await.unwrap();
        let mut owned = Vec::new();
        fs.walk_blocks(&inode, |b| owned.push(b.physical)).await.unwrap();
        assert!(!owned.is_empty());
        let free_before = fs.superblock().free_blocks_count;
        // The extent header's magic, spoilt: the tree cannot be walked.
        inode.block[0] ^= 0xff;
        fs.write_inode(LOST_FOUND, &inode).await.unwrap();
        drop(fs);

        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(codes(&report).contains(&"unwalkable-block-map"), "{}", describe(&report));
        assert!(codes(&report).contains(&"block-bitmap-differs"), "{}", describe(&report));

        let report = check(&dev, &FsckOptions::repair().force(true)).await.unwrap();
        assert_eq!(report.exit_code(), 4, "{}", describe(&report));
        for p in report.problems.iter().filter(|p| p.pass == 5 && p.code.contains("block")) {
            assert!(!p.fixed, "{}", describe(&report));
        }
        let fs = Filesystem::open(&dev).await.unwrap();
        for block in owned {
            let group = fs.group_of_block(block);
            let bitmap = fs.read_block_bitmap(group).await.unwrap();
            let index = block - fs.group_first_block(group);
            assert!(
                Filesystem::<&MemDevice>::test_bit(&bitmap, index),
                "block {block} of the unwalkable map was freed"
            );
        }
        assert_eq!(fs.superblock().free_blocks_count, free_before);
        assert_eq!(fs.superblock().state & state::VALID_FS, 0);
    }

    /// #42 `f771adccb6ac`: inodes skipped on a descriptor's
    /// `bg_itable_unused` when that descriptor failed its checksum are unseen,
    /// so the repair leaves the bitmaps alone too.
    #[tokio::test]
    async fn an_untrusted_descriptor_leaves_the_bitmaps_alone() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        let mut fs = Filesystem::open(&dev).await.unwrap();
        assert!(fs.group_descs()[0].itable_unused > 0);
        let desc = fs.group_descs()[0];
        let mut bitmap = fs.read_block_bitmap(0).await.unwrap();
        for byte in bitmap.iter_mut().skip(200).take(20) {
            *byte = 0xff;
        }
        fs.write_block(desc.block_bitmap, &bitmap).await.unwrap();
        // The descriptor checksum spoilt, written without re-stamping.
        fs.group_descs_mut()[0].checksum ^= 0xffff;
        let sb = fs.superblock().clone();
        let desc_size = sb.desc_size() as usize;
        let mut raw = vec![0u8; sb.gdt_blocks() as usize * sb.block_size() as usize];
        for (g, d) in fs.group_descs().iter().enumerate() {
            d.encode_into(&mut raw[g * desc_size..], desc_size);
        }
        let gdt_block = if sb.block_size() == 1024 { 2 } else { 1 };
        fs.write_block(gdt_block, &raw).await.unwrap();
        drop(fs);

        let report = check(&dev, &FsckOptions::repair().force(true)).await.unwrap();
        let differs = report
            .problems
            .iter()
            .find(|p| p.code == "block-bitmap-differs")
            .unwrap_or_else(|| panic!("{}", describe(&report)));
        assert!(!differs.fixed, "{}", describe(&report));
        let fs = Filesystem::open(&dev).await.unwrap();
        assert_eq!(fs.read_block_bitmap(0).await.unwrap(), bitmap);
    }

    /// #42 `5319d3d2a7d9`: a repair sets a wrong `h_refcount`, too low or
    /// too high, to the inodes found pointing at the block, restamps its
    /// checksum, and the next check is clean.
    #[tokio::test]
    async fn a_wrong_xattr_refcount_is_repaired() {
        for profile in [Profile::Ext2, Profile::Ext4] {
            for refcount in [1, 3] {
                let dev = formatted(profile, 16 * MIB).await;
                let block = share_an_xattr_block(&dev, refcount, |_, _, _| {}).await;
                let report = check(&dev, &FsckOptions::repair().force(true)).await.unwrap();
                assert_eq!(codes(&report), ["xattr-refcount-wrong"], "{}", describe(&report));
                assert!(report.problems[0].fixed);
                assert_eq!(report.exit_code(), 1);

                let fs = Filesystem::open(&dev).await.unwrap();
                let buf = fs.read_block(block).await.unwrap();
                assert_eq!(get_u32(&buf, xattr::block_off::H_REFCOUNT), 2);
                if fs.has_metadata_csum() {
                    assert!(xattr::verify_block_csum(&buf, fs.csum_seed(), block));
                }
                drop(fs);
                let again = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
                assert!(again.is_clean(), "{} {refcount}:\n{}", profile.name(), describe(&again));
            }
        }
    }

    /// A bigalloc filesystem: 64 MiB of 4 KiB blocks with 16 KiB clusters
    /// in one group, or 16 KiB and 64 KiB clusters with 256 clusters per
    /// group (16 and 4 groups).
    async fn bigalloc(cluster: u32, clusters_per_group: Option<u32>) -> MemDevice {
        let dev = MemDevice::new(64 * MIB);
        let mut params = Params::new(Profile::Ext4)
            .block_size(4096)
            .features("bigalloc")
            .cluster_size(cluster)
            .uuid(*b"0123456789abcdef")
            .mkfs_time(1_700_000_000);
        params.blocks_per_group = clusters_per_group;
        format(&dev, &params).await.unwrap();
        dev
    }

    /// #12: what the formatter writes under bigalloc checks clean, and the
    /// counts are clusters in the descriptors and blocks in the superblock.
    #[tokio::test]
    async fn a_bigalloc_filesystem_checks_clean() {
        for (cluster, cpg, groups) in [(16_384, None, 1), (16_384, Some(256), 16), (65_536, Some(256), 4)] {
            let dev = bigalloc(cluster, cpg).await;
            let fs = Filesystem::open(&dev).await.unwrap();
            let sb = fs.superblock();
            assert_eq!(sb.cluster_size(), cluster, "{cluster}");
            assert_eq!(fs.group_count(), groups, "{cluster}");
            let ratio = 1u64 << sb.cluster_bits();
            let clusters: u64 = fs.group_descs().iter().map(|d| d.free_blocks_count as u64).sum();
            assert_eq!(sb.free_blocks_count, clusters * ratio, "{cluster}");
            drop(fs);
            let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
            assert!(report.is_clean(), "{cluster} {cpg:?}:\n{}", describe(&report));
        }
    }

    /// #12: a cluster bit cleared, and a root directory whose `i_blocks`
    /// counts its block rather than its cluster, are found and repaired.
    #[tokio::test]
    async fn bigalloc_bitmaps_and_i_blocks_are_checked_in_clusters() {
        let dev = bigalloc(16_384, None).await;
        let fs = Filesystem::open(&dev).await.unwrap();
        let root = fs.read_inode(ino::ROOT).await.unwrap();
        assert_eq!(root.blocks, 16_384 / 512);
        let block = fs.resolve_block(&root, 0).await.unwrap().unwrap();
        let mut bitmap = fs.read_block_bitmap(0).await.unwrap();
        Filesystem::<&MemDevice>::set_bit(&mut bitmap, block >> 2, false);
        fs.write_block(fs.group_descs()[0].block_bitmap, &bitmap).await.unwrap();
        let mut root = root;
        root.blocks = 4096 / 512;
        fs.write_inode(ino::ROOT, &root).await.unwrap();
        drop(fs);

        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        let found = codes(&report);
        assert!(found.contains(&"block-bitmap-differs"), "{}", describe(&report));
        assert!(found.contains(&"i-blocks-wrong"), "{}", describe(&report));

        // The bitmap and counts are repaired here; i_blocks is reported.
        check(&dev, &FsckOptions::repair()).await.unwrap();
        let fs = Filesystem::open(&dev).await.unwrap();
        let bitmap = fs.read_block_bitmap(0).await.unwrap();
        assert!(Filesystem::<&MemDevice>::test_bit(&bitmap, block >> 2));
        let mut root = fs.read_inode(ino::ROOT).await.unwrap();
        root.blocks = 16_384 / 512;
        fs.write_inode(ino::ROOT, &root).await.unwrap();
        drop(fs);
        let again = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(again.is_clean(), "after repair:\n{}", describe(&again));
    }

    /// #12: lost+found moved to the block after the root directory's, in the
    /// root directory's cluster. No block is owned twice; the cluster is.
    #[tokio::test]
    async fn bigalloc_finds_a_cluster_two_inodes_share() {
        let dev = bigalloc(16_384, None).await;
        let fs = Filesystem::open(&dev).await.unwrap();
        let root = fs.read_inode(ino::ROOT).await.unwrap();
        let block = fs.resolve_block(&root, 0).await.unwrap().unwrap();
        assert_eq!(block % 4, 0);
        let lpf = crate::structs::superblock::GOOD_OLD_FIRST_INO;
        let mut inode = fs.read_inode(lpf).await.unwrap();
        inode.block[20..24].copy_from_slice(&(block as u32 + 1).to_le_bytes());
        fs.write_inode(lpf, &inode).await.unwrap();
        drop(fs);

        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        let found = codes(&report);
        assert!(found.contains(&"duplicate-cluster"), "{}", describe(&report));
        assert!(!found.contains(&"duplicate-block"), "{}", describe(&report));
    }

    // --- Audit, batch 1 (#63) ---

    /// A descriptor whose `itable_unused` hides an inode a directory names
    /// (PR_2_INOREF_IN_UNUSED): the inode pass 1 skipped is not freed, and a
    /// repairing check corrects the descriptor and restarts, as e2fsck does.
    /// It used to rewrite the bitmaps with lost+found's inode and blocks free.
    #[tokio::test]
    async fn an_inode_hidden_by_itable_unused_is_not_freed() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        let mut fs = Filesystem::open(&dev).await.unwrap();
        let ipg = fs.superblock().inodes_per_group;
        // lost+found is inode 11: say only 10 inodes were ever used, and
        // make the free count agree so pass 0 has nothing to object to.
        fs.group_descs_mut()[0].itable_unused = ipg - 10;
        fs.group_descs_mut()[0].free_inodes_count = ipg - 10;
        // The flush restamps the checksum: a buggy writer's descriptor,
        // consistent with its wrong fields.
        fs.flush_group_descs().await.unwrap();

        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(codes(&report).contains(&"entry-in-unused-inodes"), "{}", describe(&report));
        let report = check(&dev, &FsckOptions::repair()).await.unwrap();
        assert!(!codes(&report).contains(&"block-bitmap-differs"), "{}", describe(&report));

        let fs = Filesystem::open(&dev).await.unwrap();
        assert!(fs.group_descs()[0].itable_unused <= ipg - 11, "{}", describe(&report));
        let lf = fs.read_inode(11).await.unwrap();
        assert_eq!(lf.links_count, 2);
        let bitmap = fs.read_inode_bitmap(0).await.unwrap();
        assert_ne!(bitmap[1] & (1 << 2), 0, "inode 11 freed");
        let again = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(again.is_clean(), "after repair:\n{}", describe(&again));
    }

    /// `itable_unused` above the group's free inodes (PR_0_GDT_ITABLE_UNUSED)
    /// is not skipped by: the whole table is read, and repair zeroes it.
    #[tokio::test]
    async fn an_impossible_itable_unused_is_not_trusted() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        let mut fs = Filesystem::open(&dev).await.unwrap();
        let ipg = fs.superblock().inodes_per_group;
        fs.group_descs_mut()[0].itable_unused = ipg - 5;
        // The flush restamps the checksum: a buggy writer's descriptor,
        // consistent with its wrong fields.
        fs.flush_group_descs().await.unwrap();

        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        let found = codes(&report);
        assert!(found.contains(&"itable-unused-wrong"), "{}", describe(&report));
        assert!(!found.contains(&"entry-points-at-free-inode"), "{}", describe(&report));
        check(&dev, &FsckOptions::repair()).await.unwrap();
        let again = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(again.is_clean(), "after repair:\n{}", describe(&again));
    }

    /// A reserved inode's blocks are claimed (e2fsck's check_blocks on every
    /// inode below s_first_ino): a boot-loader inode's block is in use, not a
    /// block pass 5 frees. ext2, so the bitmap edit needs no checksum.
    #[tokio::test]
    async fn a_reserved_inodes_blocks_are_in_use() {
        let dev = formatted(Profile::Ext2, 16 * MIB).await;
        let mut fs = Filesystem::open(&dev).await.unwrap();
        let sb = fs.superblock().clone();
        let last_group = sb.group_count() - 1;
        let block = sb.blocks_count - 1;
        let first = fs.group_first_block(last_group);

        let mut bitmap = fs.read_block_bitmap(last_group).await.unwrap();
        let bit = block - first;
        assert_eq!(bitmap[(bit / 8) as usize] & (1 << (bit % 8)), 0, "block not free");
        Filesystem::<&MemDevice>::set_bit(&mut bitmap, bit, true);
        let at = fs.group_descs()[last_group as usize].block_bitmap;
        fs.write_block(at, &bitmap).await.unwrap();
        fs.group_descs_mut()[last_group as usize].free_blocks_count -= 1;
        fs.flush_group_descs().await.unwrap();
        fs.superblock_mut().free_blocks_count -= 1;
        fs.flush_superblock().await.unwrap();

        let mut boot = fs.read_inode(5).await.unwrap();
        boot.block[..4].copy_from_slice(&(block as u32).to_le_bytes());
        boot.blocks = sb.block_size() as u64 / 512;
        fs.write_inode(5, &boot).await.unwrap();

        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(report.is_clean(), "{}", describe(&report));
    }

    /// A directory's corrupt `i_size` neither hangs pass 2 nor hides names:
    /// the mapped blocks are read, and repair sets the size from them
    /// (PR_1_BAD_I_SIZE).
    #[tokio::test]
    async fn a_directory_size_past_its_blocks_is_repaired() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        let fs = Filesystem::open(&dev).await.unwrap();
        let mut root = fs.read_inode(ino::ROOT).await.unwrap();
        let right = root.size;
        root.size = 1 << 50;
        fs.write_inode(ino::ROOT, &root).await.unwrap();

        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(codes(&report).contains(&"dir-size-wrong"), "{}", describe(&report));
        assert!(!codes(&report).contains(&"link-count-wrong"), "{}", describe(&report));
        check(&dev, &FsckOptions::repair()).await.unwrap();
        let fs = Filesystem::open(&dev).await.unwrap();
        assert_eq!(fs.read_inode(ino::ROOT).await.unwrap().size, right);
        let again = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(again.is_clean(), "after repair:\n{}", describe(&again));
    }

    /// An extent index pointing at itself is refused by depth, not walked
    /// until memory runs out.
    #[tokio::test]
    async fn a_self_referencing_extent_index_is_refused() {
        let dev = formatted(Profile::Ext4, 16 * MIB).await;
        let fs = Filesystem::open(&dev).await.unwrap();
        let bs = fs.block_size() as usize;
        let node_block = fs.superblock().blocks_count - 1;

        let header = |entries: u16, max: u16, depth: u16| {
            let mut h = [0u8; 12];
            h[0..2].copy_from_slice(&0xf30au16.to_le_bytes());
            h[2..4].copy_from_slice(&entries.to_le_bytes());
            h[4..6].copy_from_slice(&max.to_le_bytes());
            h[6..8].copy_from_slice(&depth.to_le_bytes());
            h
        };
        let index = |leaf: u64| {
            let mut e = [0u8; 12];
            e[4..8].copy_from_slice(&(leaf as u32).to_le_bytes());
            e
        };
        let max = ((bs - 12) / 12) as u16;
        let mut node = vec![0u8; bs];
        node[..12].copy_from_slice(&header(max, max, 1));
        for i in 0..max as usize {
            node[12 + i * 12..24 + i * 12].copy_from_slice(&index(node_block));
        }
        fs.write_block(node_block, &node).await.unwrap();

        let mut root = fs.read_inode(ino::ROOT).await.unwrap();
        root.block = [0; 60];
        root.block[..12].copy_from_slice(&header(1, 4, 1));
        root.block[12..24].copy_from_slice(&index(node_block));
        fs.write_inode(ino::ROOT, &root).await.unwrap();

        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(codes(&report).contains(&"unwalkable-block-map"), "{}", describe(&report));
    }

    /// The whole device.
    async fn bytes_of(dev: &MemDevice) -> Vec<u8> {
        let mut all = vec![0u8; dev.size() as usize];
        dev.read_at(0, &mut all).await.unwrap();
        all
    }

    /// Zero `len` bytes at `at`.
    async fn wipe(dev: &MemDevice, at: u64, len: usize) {
        dev.write_at(at, &vec![0u8; len]).await.unwrap();
    }

    /// 1 KiB blocks: the descriptors start at byte 2048, and group 1's backup
    /// is block 8193.
    async fn small_blocks(profile: Profile, features: &str, size: u64) -> MemDevice {
        let dev = MemDevice::new(size);
        let params = Params::new(profile)
            .block_size(1024)
            .features(features)
            .uuid(*b"0123456789abcdef")
            .mkfs_time(1_700_000_000);
        format(&dev, &params).await.unwrap();
        dev
    }

    /// Where every bitmap and inode table is.
    async fn pointers(dev: &MemDevice) -> Vec<(u64, u64, u64)> {
        let fs = Filesystem::open(dev).await.unwrap();
        fs.group_descs()
            .iter()
            .map(|d| (d.block_bitmap, d.inode_bitmap, d.inode_table))
            .collect()
    }

    /// `-fn` finds `code` and writes nothing, `-fy` repairs it, and then the
    /// filesystem checks clean with its metadata where it was.
    async fn recovers(what: &str, dev: &MemDevice, code: &str, want: &[(u64, u64, u64)]) {
        let before = bytes_of(dev).await;
        let report = check(dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(codes(&report).contains(&code), "{what}:\n{}", describe(&report));
        assert_eq!(report.exit_code(), 4, "{what}:\n{}", describe(&report));
        assert!(bytes_of(dev).await == before, "{what}: a read-only check wrote");

        let report = check(dev, &FsckOptions::repair()).await.unwrap();
        assert_eq!(report.exit_code(), 1, "{what}:\n{}", describe(&report));
        assert_eq!(pointers(dev).await, want, "{what}");
        let fs = Filesystem::open(dev).await.unwrap();
        assert_eq!(fs.superblock().block_group_nr, 0, "{what}");
        let report = check(dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(report.is_clean(), "{what}: after repair:\n{}", describe(&report));
    }

    /// #86: descriptors with impossible pointers are replaced from a backup,
    /// under each checksum scheme, in the classic table and under meta_bg.
    #[tokio::test]
    async fn damaged_descriptors_are_taken_from_a_backup() {
        let layouts = [
            (Profile::Ext4, ""),
            (Profile::Ext4, "^metadata_csum,uninit_bg"),
            (Profile::Ext4, "meta_bg,^resize_inode"),
            (Profile::Ext3, ""),
            (Profile::Ext2, ""),
        ];
        for (profile, features) in layouts {
            for (damage, at, len) in [("group 0's", 2048, 32), ("the first block of", 2048, 1024)] {
                let what = format!("{} {features}: {damage} descriptors", profile.name());
                let dev = small_blocks(profile, features, 64 * MIB).await;
                let want = pointers(&dev).await;
                wipe(&dev, at, len).await;
                recovers(&what, &dev, "group-descs-bad", &want).await;
            }
        }
    }

    /// A pointer that is wrong under a valid checksum — what this checker used
    /// to leave behind (#86) — is caught too, by where it points.
    #[tokio::test]
    async fn a_stamped_impossible_descriptor_is_taken_from_a_backup() {
        for on_metadata in [false, true] {
            let dev = small_blocks(Profile::Ext4, "", 64 * MIB).await;
            let want = pointers(&dev).await;
            let mut fs = Filesystem::open(&dev).await.unwrap();
            let other = fs.group_descs()[1].inode_table;
            fs.group_descs_mut()[2].block_bitmap = if on_metadata { other } else { 1 << 30 };
            fs.flush_primary_group_descs().await.unwrap();
            recovers("stamped", &dev, "group-descs-bad", &want).await;
        }
    }

    /// Preening halts on it: only the superblock is written, to record the
    /// errors, and a repair afterwards still recovers everything.
    #[tokio::test]
    async fn preening_halts_on_damaged_descriptors() {
        let dev = small_blocks(Profile::Ext4, "", 64 * MIB).await;
        let want = pointers(&dev).await;
        wipe(&dev, 2048, 64).await;
        let before = bytes_of(&dev).await;
        let report = check(&dev, &FsckOptions::preen()).await.unwrap();
        assert!(report.preen_halted, "{}", describe(&report));
        assert_eq!(report.exit_code(), 4);
        let after = bytes_of(&dev).await;
        assert!(before[..1024] == after[..1024] && before[2048..] == after[2048..]);
        let fs = Filesystem::open(&dev).await.unwrap();
        assert_ne!(fs.superblock().state & state::ERROR_FS, 0);
        recovers("after a preen", &dev, "group-descs-bad", &want).await;
    }

    /// With no backup fit to use, nothing at all is written: not where every
    /// backup is damaged as well, not where there is only one group, and not
    /// where the backup is some other filesystem's.
    #[tokio::test]
    async fn damaged_descriptors_without_a_backup_are_left_alone() {
        let refused = |what: &'static str, dev: MemDevice| async move {
            wipe(&dev, 2048, 64).await;
            let before = bytes_of(&dev).await;
            let report = check(&dev, &FsckOptions::repair()).await.unwrap();
            assert_eq!(report.exit_code(), 4, "{what}:\n{}", describe(&report));
            assert!(!report.repaired_anything(), "{what}:\n{}", describe(&report));
            assert!(codes(&report).contains(&"bad-desc-pointer"), "{what}");
            assert!(bytes_of(&dev).await == before, "{what}: written");
        };

        // 16 MiB is two groups, so group 1's is the only backup.
        let dev = small_blocks(Profile::Ext4, "", 16 * MIB).await;
        wipe(&dev, 8194 * 1024, 64).await;
        refused("damaged backup", dev).await;

        refused("one group", small_blocks(Profile::Ext4, "", 8 * MIB).await).await;

        let dev = small_blocks(Profile::Ext4, "", 16 * MIB).await;
        let mut fs = Filesystem::open(&dev).await.unwrap();
        fs.superblock_mut().uuid = *b"another uuid 456";
        fs.flush_superblock().await.unwrap();
        drop(fs);
        refused("another filesystem's backup", dev).await;
    }

    /// The first backup is damaged and the next one is not.
    #[tokio::test]
    async fn a_damaged_backup_is_passed_over() {
        let dev = small_blocks(Profile::Ext4, "", 64 * MIB).await;
        let want = pointers(&dev).await;
        wipe(&dev, 2048, 1024).await;
        wipe(&dev, 8194 * 1024, 1024).await;
        recovers("second backup", &dev, "group-descs-bad", &want).await;
    }

    /// A primary superblock that is gone, alone and with its descriptors, at
    /// two block sizes. A preen does not go looking, as `e2fsck -p` does not.
    #[tokio::test]
    async fn a_lost_primary_superblock_is_taken_from_a_backup() {
        for (block_size, size) in [(1024u32, 64 * MIB), (4096, 256 * MIB)] {
            for descs_too in [false, true] {
                let dev = MemDevice::new(size);
                let params = Params::new(Profile::Ext4)
                    .block_size(block_size)
                    .uuid(*b"0123456789abcdef");
                format(&dev, &params).await.unwrap();
                let want = pointers(&dev).await;
                wipe(&dev, 1024, 1024).await;
                if descs_too {
                    wipe(&dev, 2048.max(block_size as u64), 1024).await;
                }
                assert!(check(&dev, &FsckOptions::preen()).await.is_err());
                let what = format!("{block_size}, descriptors too: {descs_too}");
                recovers(&what, &dev, "superblock-invalid", &want).await;
            }
        }
        // And something that never was one stays an error.
        let blank = MemDevice::new(64 * MIB);
        assert!(check(&blank, &FsckOptions::repair()).await.is_err());
        assert!(bytes_of(&blank).await.iter().all(|&b| b == 0));
    }

    /// Inode tables left unwritten on a used medium: the backup's descriptors
    /// no longer say which, so what they hold is told from an inode by its
    /// checksum, and zeroed.
    #[tokio::test]
    async fn unwritten_inode_tables_are_not_taken_for_inodes() {
        let dev = MemDevice::new(64 * MIB);
        dev.write_at(0, &vec![0xa5u8; 64 * MIB as usize]).await.unwrap();
        let params = Params::new(Profile::Ext4)
            .block_size(1024)
            .uuid(*b"0123456789abcdef")
            .lazy_itable_init(true);
        format(&dev, &params).await.unwrap();
        let want = pointers(&dev).await;
        wipe(&dev, 2048, 64).await;
        recovers("lazy", &dev, "unwritten-inodes", &want).await;
    }

    /// An inode made since the backup was written, in inodes the backup calls
    /// never used, is found and kept — and if it is damaged, nothing is
    /// repaired from descriptors that cannot account for it.
    #[tokio::test]
    async fn an_inode_newer_than_the_backup_is_kept() {
        for damaged in [false, true] {
            let dev = small_blocks(Profile::Ext4, "", 64 * MIB).await;
            let fs = Filesystem::open(&dev).await.unwrap();
            // An empty file, inode 13, named in lost+found's first block.
            let lpf = fs.read_inode(11).await.unwrap();
            let file = Inode {
                mode: mode::IFREG | 0o644,
                links_count: 1,
                ..Inode::default()
            };
            fs.write_inode(13, &file).await.unwrap();
            let at = fs.resolve_block(&lpf, 0).await.unwrap().unwrap();
            let mut block = fs.read_block(at).await.unwrap();
            // ".." keeps 12 bytes and the new name takes the rest.
            let rest = u16::from_le_bytes([block[16], block[17]]) - 12;
            block[16..18].copy_from_slice(&12u16.to_le_bytes());
            block[24..28].copy_from_slice(&13u32.to_le_bytes());
            block[28..30].copy_from_slice(&rest.to_le_bytes());
            block[30] = 5;
            block[31] = file_type::REG_FILE;
            block[32..37].copy_from_slice(b"proof");
            fs.stamp_dir_block(&mut block, 11, lpf.generation);
            fs.write_block(at, &block).await.unwrap();
            if damaged {
                let (_, at, offset) = fs.inode_location(13).unwrap();
                let mut block = fs.read_block(at).await.unwrap();
                block[offset + 4] ^= 1;
                fs.write_block(at, &block).await.unwrap();
            }
            drop(fs);
            wipe(&dev, 2048, 64).await;

            let before = bytes_of(&dev).await;
            let report = check(&dev, &FsckOptions::repair()).await.unwrap();
            if damaged {
                assert!(codes(&report).contains(&"backup-incomplete"), "{}", describe(&report));
                assert_eq!(report.exit_code(), 4);
                assert!(!report.repaired_anything(), "{}", describe(&report));
                assert!(bytes_of(&dev).await == before, "written");
                continue;
            }
            assert_eq!(report.exit_code(), 1, "{}", describe(&report));
            let fs = Filesystem::open(&dev).await.unwrap();
            assert_eq!(fs.resolve_path("/lost+found/proof").await.unwrap(), Some(13));
            let bitmap = fs.read_inode_bitmap(0).await.unwrap();
            assert_ne!(bitmap[1] & (1 << 4), 0, "inode 13 free");
            let again = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
            assert!(again.is_clean(), "{}", describe(&again));
        }
    }

    /// `-b`: a check from a named backup is never skipped, and one that
    /// writes puts the primary right from it.
    #[tokio::test]
    async fn a_named_backup_replaces_the_primary() {
        let dev = small_blocks(Profile::Ext4, "", 64 * MIB).await;
        let want = pointers(&dev).await;
        wipe(&dev, 1024, 2048).await;
        let yes = FsckOptions { repair: true, ..FsckOptions::default() };
        assert!(check_backup(&dev, 8192, None, &yes).await.is_err());
        assert!(check_backup(&dev, 8193, Some(4096), &yes).await.is_err());
        let report = check_backup(&dev, 24577, Some(1024), &yes).await.unwrap();
        assert!(!report.skipped());
        assert_eq!(report.exit_code(), 1, "{}", describe(&report));
        assert_eq!(pointers(&dev).await, want);
        let again = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(again.is_clean(), "{}", describe(&again));
    }
}
