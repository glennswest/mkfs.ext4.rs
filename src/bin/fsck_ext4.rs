//! `fsck.ext4` — check, and optionally repair, an ext2/ext3/ext4 filesystem.
//!
//! Exit codes follow `e2fsck`: 0 clean, 1 errors corrected, 4 errors left
//! uncorrected, 8 an operational error, 16 a usage error. A caller that
//! already scripts around `e2fsck` does not have to learn anything new.
//!
//! As with `e2fsck`, a filesystem that is clean and not due for a check is
//! skipped unless `-f` is given, and `-y` alone does not force a check.
//!
//! The command line is `e2fsck`'s. `-n`, `-y`, `-p`/`-a`, `-f`, `-v`, `-t`
//! `-C fd` and `-b block` (with `-B size`) work. The flags of `e2fsck`'s this
//! checker cannot honour — `-c -D -E -j -k -l -L -z`, and `-B` without `-b` —
//! are refused with exit 16 and say so;
//! none of them is ever accepted and ignored. Anything else is a usage error,
//! also 16: never clap's 2, which to an `e2fsck` caller means "errors
//! corrected, reboot".

use std::time::Instant;

use clap::error::ErrorKind;
use clap::Parser;

use mkfs_ext4::device::FileDevice;
use mkfs_ext4::fsck::{self, CheckScope, FsckOptions, Severity};

/// `e2fsck`'s `FSCK_ERROR`: an operational error, and an option conflict.
const EXIT_ERROR: i32 = 8;
/// `e2fsck`'s `FSCK_USAGE`.
const EXIT_USAGE: i32 = 16;

#[derive(Parser, Debug)]
#[command(
    name = "fsck.ext4",
    about = "Check and repair an ext2/ext3/ext4 filesystem",
    version
)]
struct Args {
    /// Device or image file to check.
    device: String,

    /// Answer no to everything: report problems, change nothing. The default.
    #[arg(short = 'n', long)]
    no: bool,

    /// Answer yes to everything: repair what can be repaired.
    #[arg(short = 'y', long)]
    yes: bool,

    /// Preen (-a is the same): repair what is safe without asking, and stop
    /// with exit 4 on anything that needs a person.
    #[arg(short = 'p', short_alias = 'a', long)]
    preen: bool,

    /// Check even if the filesystem is marked clean.
    #[arg(short = 'f', long)]
    force: bool,

    /// Say more.
    #[arg(short = 'v', long)]
    verbose: bool,

    /// Print how long the check took.
    #[arg(short = 't', action = clap::ArgAction::Count)]
    timing: u8,

    /// Progress to this file descriptor. Accepted and ignored: this checker
    /// reports no progress.
    #[arg(short = 'C', value_name = "FD", allow_negative_numbers = true)]
    progress_fd: Option<i32>,

    /// Use the superblock backup at this block, and the group descriptors
    /// after it, in place of the primary's.
    #[arg(short = 'b', value_name = "BLOCK")]
    superblock: Option<u64>,

    /// The block size `-b` counts in; without it every size is tried.
    #[arg(short = 'B', value_name = "SIZE")]
    blocksize: Option<u32>,

    // e2fsck's flags that change nothing here, accepted so scripts carry
    // over: -r (interactive repair, "what we do by default, anyway"), -d
    // (debugging output), -F (flush buffers first: every open here is
    // uncached), -I / -P (cache size hints for inode and dirent buffers).
    #[arg(short = 'r', hide = true)]
    _interactive: bool,
    #[arg(short = 'd', hide = true, action = clap::ArgAction::Count)]
    _debug: u8,
    #[arg(short = 'F', hide = true)]
    _flush: bool,
    #[arg(short = 'I', hide = true, value_name = "BUFFERS")]
    _inode_buffer_blocks: Option<u32>,
    #[arg(short = 'P', hide = true, value_name = "SIZE")]
    _process_inode_size: Option<u32>,

    // e2fsck's flags this checker cannot honour. Declared so they are refused
    // by name, with e2fsck's usage exit, rather than as unknown arguments.
    #[arg(short = 'c', hide = true, action = clap::ArgAction::Count)]
    badblocks: u8,
    #[arg(short = 'D', hide = true)]
    optimize_dirs: bool,
    #[arg(short = 'E', hide = true)]
    extended: Option<String>,
    #[arg(short = 'j', hide = true)]
    journal: Option<String>,
    #[arg(short = 'k', hide = true)]
    keep_badblocks: bool,
    #[arg(short = 'l', hide = true)]
    bad_blocks_file: Option<String>,
    #[arg(short = 'L', hide = true)]
    set_bad_blocks_file: Option<String>,
    #[arg(short = 'z', hide = true)]
    undo_file: Option<String>,
}

impl Args {
    /// The backup superblock to use. Block 0 is e2fsck's "none given".
    fn backup(&self) -> Option<u64> {
        self.superblock.filter(|&block| block != 0)
    }

    /// The first `e2fsck` flag given that this checker does not support, with
    /// what it would have done.
    fn unsupported(&self) -> Option<&'static str> {
        [
            (
                self.blocksize.is_some() && self.backup().is_none(),
                "-B (superblock block size) without -b",
            ),
            (self.badblocks > 0, "-c (scan for bad blocks)"),
            (self.optimize_dirs, "-D (optimize directories)"),
            (self.extended.is_some(), "-E (extended options)"),
            (self.journal.is_some(), "-j (external journal)"),
            (self.keep_badblocks, "-k (keep the bad blocks list)"),
            (self.bad_blocks_file.is_some(), "-l (add to the bad blocks list)"),
            (self.set_bad_blocks_file.is_some(), "-L (set the bad blocks list)"),
            (self.undo_file.is_some(), "-z (undo file)"),
        ]
        .into_iter()
        .find_map(|(given, flag)| given.then_some(flag))
    }
}

#[tokio::main]
async fn main() {
    let args = match Args::try_parse() {
        Ok(args) => args,
        Err(e) => {
            let _ = e.print();
            std::process::exit(match e.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => 0,
                _ => EXIT_USAGE,
            });
        }
    };

    let started = Instant::now();
    let code = run(&args).await;
    if args.timing > 0 {
        println!(
            "{}: time: {:.2} s",
            args.device,
            started.elapsed().as_secs_f64()
        );
    }
    std::process::exit(code);
}

async fn run(args: &Args) -> i32 {
    if let Some(flag) = args.unsupported() {
        eprintln!("fsck.ext4: {flag} is not supported by this checker");
        return EXIT_USAGE;
    }
    if [args.no, args.yes, args.preen].iter().filter(|&&f| f).count() > 1 {
        // e2fsck's wording, and its fatal_error exit.
        eprintln!("fsck.ext4: Only one of the options -p/-a, -n or -y may be specified.");
        return EXIT_ERROR;
    }

    if let Some(size) = args.blocksize {
        if !size.is_power_of_two() || !(1024..=65536).contains(&size) {
            eprintln!("fsck.ext4: -B {size} is not a block size (1024 to 65536, a power of two)");
            return EXIT_USAGE;
        }
    }

    #[cfg(target_os = "linux")]
    let opened = if args.yes || args.preen {
        FileDevice::open_exclusive(&args.device).await
    } else {
        FileDevice::open_read_only(&args.device).await
    };
    // e2fsck opens read-write only when it may repair (unix.c, EXT2_FLAG_RW).
    #[cfg(not(target_os = "linux"))]
    let opened = if args.yes || args.preen {
        FileDevice::open(&args.device).await
    } else {
        FileDevice::open_read_only(&args.device).await
    };
    let device = match opened {
        Ok(d) => d,
        Err(e) => {
            eprintln!("fsck.ext4: cannot open {}: {e}", args.device);
            return EXIT_ERROR;
        }
    };

    let options = FsckOptions {
        repair: args.yes,
        force: args.force,
        preen: args.preen,
    };

    let checked = match args.backup() {
        Some(block) => fsck::check_backup(device, block, args.blocksize, &options).await,
        None => fsck::check(device, &options).await,
    };
    let report = match checked {
        Ok(r) => r,
        Err(e) => {
            eprintln!("fsck.ext4: {}: {e}", args.device);
            return EXIT_ERROR;
        }
    };

    // What was done before the check, e2fsck's way: "DEVICE: recovering
    // journal", "Clearing orphaned inode ...".
    for note in report.notes() {
        println!("{}: {}", args.device, note.message);
    }

    match &report.scope {
        CheckScope::Skipped { next_check } => {
            let note = match next_check {
                Some(1) => " (check after next mount)".to_string(),
                Some(n) => format!(" (check in {n} mounts)"),
                None => String::new(),
            };
            println!(
                "{}: clean, {}/{} files, {}/{} blocks{note}",
                args.device,
                report.inodes_used,
                report.inodes_count,
                report.blocks_used,
                report.blocks_count
            );
            return report.exit_code();
        }
        CheckScope::Due(reason) => println!("{} {reason}, check forced.", args.device),
        CheckScope::Forced => {}
    }

    for problem in report.problems.iter().filter(|p| !p.is_note()) {
        let mark = match (problem.fixed, problem.severity) {
            (true, _) => "FIXED",
            (false, Severity::Info) => "note ",
            (false, Severity::Fixable) => "FIX? ",
            (false, Severity::Serious) => "ERROR",
        };
        println!("{mark} [pass {}] {}", problem.pass, problem.message);
    }

    if report.preen_halted {
        // e2fsck's preenhalt, word for word, and on stderr as e2fsck 1.47.3
        // prints it (#18).
        eprintln!(
            "\n\n{}: UNEXPECTED INCONSISTENCY; RUN fsck MANUALLY.\n\t(i.e., without -a or -p options)",
            args.device
        );
        return report.exit_code();
    }

    if report.is_clean() {
        println!("{}: clean", args.device);
    }
    println!(
        "{}: {}/{} files, {}/{} blocks",
        args.device,
        report.inodes_used,
        report.inodes_count,
        report.blocks_used,
        report.blocks_count
    );

    if args.verbose {
        println!("{} directories", report.directories);
    }
    if report.unfixed().next().is_some()
        && !args.yes
        && !args.preen
        && report.unfixed().all(|p| p.severity == Severity::Fixable)
    {
        println!("\nRun with -y to repair.");
    }

    report.exit_code()
}
