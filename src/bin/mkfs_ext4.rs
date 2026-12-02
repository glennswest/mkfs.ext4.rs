//! `mkfs.ext4` — create an ext2, ext3 or ext4 filesystem.
//!
//! Flags follow `mke2fs` where they mean the same thing, so muscle memory and
//! existing scripts carry over.

use clap::Parser;

use mkfs_ext4::device::{BlockDevice, FileDevice, Prefix};
use mkfs_ext4::format::format;
use mkfs_ext4::params::{E2fsprogs, JournalSize, Params, Profile};

#[derive(Parser, Debug)]
#[command(
    name = "mkfs.ext4",
    about = "Create an ext2/ext3/ext4 filesystem",
    version
)]
struct Args {
    /// Device or image file to format.
    device: String,

    /// Size of the filesystem, as `mke2fs` reads it: a plain number counts
    /// blocks of the `-b` size (1 KiB without `-b`); a `s`, `K`, `M`, `G` or
    /// `T` suffix gives 512-byte sectors, KiB, MiB, GiB or TiB. Defaults to
    /// the whole device, and may not exceed it.
    blocks_count: Option<String>,

    /// Filesystem type: ext2, ext3 or ext4.
    #[arg(short = 't', long = "type", default_value = "ext4")]
    fs_type: String,

    /// Block size in bytes (a `k` suffix names KiB, as `mke2fs -b 4k`).
    #[arg(short = 'b', long)]
    block_size: Option<String>,

    /// The device's logical sector size. The block size is never smaller.
    #[arg(long)]
    sector_size: Option<u32>,

    /// Inode size in bytes.
    #[arg(short = 'I')]
    inode_size: Option<u16>,

    /// Total number of inodes.
    #[arg(short = 'N')]
    inodes_count: Option<u32>,

    /// Bytes per inode (a `k`/`m` suffix names its unit).
    #[arg(short = 'i')]
    inode_ratio: Option<String>,

    /// Percentage of blocks reserved for the super-user.
    #[arg(short = 'm', default_value_t = 5.0)]
    reserved_percent: f64,

    /// Volume label.
    #[arg(short = 'L', long)]
    label: Option<String>,

    /// Filesystem UUID, or `clear`, `random` or `time`, as `mke2fs -U`.
    #[arg(short = 'U', long)]
    uuid: Option<String>,

    /// Feature list, as `mke2fs -O` takes it. `^feature` clears one. May be
    /// given more than once; the lists are joined in order.
    #[arg(short = 'O', long, action = clap::ArgAction::Append)]
    features: Vec<String>,

    /// Usage types from `mke2fs.conf` (`news`, `largefile`, `small`, ...),
    /// comma separated, in place of the size class.
    #[arg(short = 'T')]
    usage_types: Option<String>,

    /// Create a journal (ext2 becomes ext3), as `mke2fs -j`.
    #[arg(short = 'j')]
    journal: bool,

    /// Extended options, as `mke2fs -E`: `lazy_itable_init=`,
    /// `lazy_journal_init=0`, `assume_storage_prezeroed=`, `nodiscard`,
    /// `discard`, `first_meta_bg=`, `mmp_update_interval=`, `hash_seed=`.
    #[arg(short = 'E', action = clap::ArgAction::Append)]
    extended: Vec<String>,

    /// Force: accepted for `mke2fs` scripts. This formatter never asks.
    #[arg(short = 'F', action = clap::ArgAction::Count)]
    _force: u8,

    /// Verbose: accepted for `mke2fs` scripts.
    #[arg(short = 'v')]
    _verbose: bool,

    /// Direct I/O: accepted for `mke2fs` scripts; it does not change what is
    /// written.
    #[arg(short = 'D')]
    _direct_io: bool,

    /// Deprecated `mke2fs -K` (do not discard): this formatter never discards.
    #[arg(short = 'K')]
    _keep: bool,

    /// Error behaviour; only `continue`, `mke2fs`'s default, is supported.
    #[arg(short = 'e')]
    errors: Option<String>,

    /// Filesystem revision; only 1 (dynamic) is supported.
    #[arg(short = 'r')]
    revision: Option<u32>,

    // mke2fs flags this formatter cannot honour: declared so each is refused
    // by name rather than as an unknown argument.
    #[arg(short = 'c', hide = true, action = clap::ArgAction::Count)]
    badblocks_scan: u8,
    #[arg(short = 'l', hide = true)]
    badblocks_file: Option<String>,
    #[arg(short = 'd', hide = true)]
    root_directory: Option<String>,
    #[arg(short = 'M', hide = true)]
    last_mounted: Option<String>,
    #[arg(short = 'o', hide = true)]
    creator_os: Option<String>,
    #[arg(short = 'S', hide = true)]
    super_only: bool,
    #[arg(short = 'z', hide = true)]
    undo_file: Option<String>,

    /// Blocks per group.
    #[arg(short = 'g')]
    blocks_per_group: Option<u32>,

    /// Cluster size in bytes under `-O bigalloc` (a k/m/g suffix names its
    /// unit), as `mke2fs -C`. 16 blocks when not given.
    #[arg(short = 'C')]
    cluster_size: Option<String>,

    /// Groups per flex group.
    #[arg(short = 'G')]
    flex_bg_size: Option<u32>,

    /// Journal options, as `mke2fs -J`: `size=MiB`. A bare number is a size
    /// in blocks (this formatter's own form); zero creates no journal.
    #[arg(short = 'J', long)]
    journal_options: Option<String>,

    /// Create no journal, whatever the filesystem type would default to.
    #[arg(long)]
    no_journal: bool,

    /// Write only the part of each inode table in use, as `mke2fs -E
    /// lazy_itable_init=1`. Needs descriptor checksums (`metadata_csum` or
    /// `uninit_bg`) to vouch for the rest; without them every table is
    /// still zeroed.
    #[arg(long)]
    lazy_itable_init: bool,

    /// The device already reads back as zeros, so the inode tables and the
    /// journal body need not be written. Produces an identical filesystem
    /// from far fewer writes. True of a fresh sparse file, an untouched thin
    /// volume, or a device just discarded — and of nothing else.
    #[arg(long)]
    zeroed_medium: bool,

    /// Creation timestamp, for a reproducible image.
    #[arg(long)]
    mkfs_time: Option<u64>,

    /// Seconds between multiple-mount-protection heartbeats. Implies -O mmp.
    #[arg(long)]
    mmp_update_interval: Option<u16>,

    /// Write what this e2fsprogs release's mke2fs writes where releases
    /// differ (the orphan file's size): 1.47.3 or 1.47.4, the default.
    #[arg(long, value_name = "VERSION")]
    e2fsprogs: Option<String>,

    /// Report what would be done and write nothing.
    #[arg(short = 'n', long)]
    dry_run: bool,

    /// Say less.
    #[arg(short = 'q', long)]
    quiet: bool,
}

/// `mke2fs -C`: `parse_num_blocks2(arg, -1)`, bytes with an optional
/// `k`/`m`/`g`/`t` (or `s`, sectors) suffix, then `invalid cluster size`
/// unless above 1 KiB and at most 512 MiB.
fn parse_cluster_size(arg: &str) -> anyhow::Result<u32> {
    parse_bytes(arg)
        .filter(|&n| n > 1024 && n <= 512 << 20)
        .map(|n| n as u32)
        .ok_or_else(|| anyhow::anyhow!("invalid cluster size - {arg}"))
}

/// `mke2fs -U`: a UUID, or `clear` (the null UUID), `random`, or `time`
/// (`uuid_generate_time`: a version-1 UUID; with no hardware address to hand,
/// a random node with the multicast bit set, as libuuid makes it).
fn parse_uuid(s: &str) -> anyhow::Result<[u8; 16]> {
    match s {
        "clear" | "null" => Ok([0; 16]),
        "random" => Ok(*uuid::Uuid::new_v4().as_bytes()),
        "time" => {
            // RFC 4122 version 1: 100 ns ticks since 1582-10-15, a random
            // clock sequence, and a random node with the multicast bit set.
            let since_unix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            let ticks = since_unix.as_nanos() as u64 / 100 + 0x01B2_1DD2_1381_4000;
            let rand = *uuid::Uuid::new_v4().as_bytes();
            let mut u = [0u8; 16];
            u[0..4].copy_from_slice(&(ticks as u32).to_be_bytes());
            u[4..6].copy_from_slice(&((ticks >> 32) as u16).to_be_bytes());
            u[6..8].copy_from_slice(&(((ticks >> 48) as u16 & 0x0fff) | 0x1000).to_be_bytes());
            u[8] = (rand[0] & 0x3f) | 0x80;
            u[9] = rand[1];
            u[10..16].copy_from_slice(&rand[2..8]);
            u[10] |= 1;
            Ok(u)
        }
        _ => Ok(*uuid::Uuid::parse_str(s)
            .map_err(|_| anyhow::anyhow!("could not parse UUID: {s}"))?
            .as_bytes()),
    }
}

/// `strtoull(s, &end, 0)`: the number at the start of `s` (`0x` hex, a
/// leading `0` octal, decimal otherwise) and what follows it.
fn strtoull(s: &str) -> Option<(u64, &str)> {
    let (radix, body) = if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        (16, h)
    } else if s.len() > 1 && s.starts_with('0') {
        (8, &s[1..])
    } else {
        (10, s)
    };
    let len = body.find(|c: char| !c.is_digit(radix)).unwrap_or(body.len());
    if len == 0 && radix != 8 {
        return None;
    }
    let value = if len == 0 { 0 } else { u64::from_str_radix(&body[..len], radix).ok()? };
    Some((value, &body[len..]))
}

/// The multiplier `parse_num_blocks2` gives a suffix, or `unit` for none.
fn suffix_scale(suffix: &str, unit: u64) -> Option<u64> {
    Some(match suffix {
        "" => unit,
        "s" => 512,
        "k" | "K" => 1 << 10,
        "m" | "M" => 1 << 20,
        "g" | "G" => 1 << 30,
        "t" | "T" => 1 << 40,
        _ => return None,
    })
}

/// `parse_num_blocks2(arg, -1)`, as `mke2fs` reads `-b` and `-i`: bytes, or
/// the unit a suffix names.
fn parse_bytes(arg: &str) -> Option<u64> {
    let (n, rest) = strtoull(arg)?;
    n.checked_mul(suffix_scale(rest, 1)?)
}

/// The filesystem's size in bytes for `mke2fs`'s `BLOCKS` argument, as its
/// `parse_num_blocks2` reads it: a plain number in units of the `-b` block
/// size, or of 1 KiB when the block size is still to be chosen (`mke2fs`
/// divides that count by `blocksize / 1024` once it has chosen); a suffix
/// names its own unit. Rounded down to that unit, and never zero.
fn requested_bytes(arg: &str, block_size: Option<u32>) -> anyhow::Result<u64> {
    let unit = u64::from(block_size.unwrap_or(1024));
    let bytes = strtoull(arg)
        .and_then(|(n, rest)| n.checked_mul(suffix_scale(rest, unit)?))
        .ok_or_else(|| anyhow::anyhow!("invalid blocks '{arg}'"))?;
    let bytes = bytes / unit * unit;
    if bytes == 0 {
        anyhow::bail!("invalid blocks '{arg}': the filesystem would be empty");
    }
    Ok(bytes)
}

/// mke2fs: a size taken from the device is rounded down to whole pages
/// when a page is larger than a block (`sys_page_size`), so the last
/// partial page of a device is never part of the filesystem. A size given
/// on the command line is taken as it is.
fn page_rounded(bytes: u64) -> u64 {
    #[cfg(unix)]
    let page = rustix::param::page_size() as u64;
    #[cfg(not(unix))]
    let page = 4096u64;
    bytes / page * page
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // mke2fs's usage() exits 1; clap's own exit would be 2.
    let args = match Args::try_parse() {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            std::process::exit(match e.kind() {
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => 0,
                _ => 1,
            });
        }
    };
    if let Some(flag) = args.unsupported() {
        anyhow::bail!("{flag} is not supported by this formatter");
    }
    if let Some(e) = args.errors.as_deref() {
        match e {
            "continue" => {}
            "remount-ro" | "panic" => {
                anyhow::bail!("-e {e}: only the default error behaviour, continue, is supported")
            }
            _ => anyhow::bail!("bad error behavior - {e}"),
        }
    }
    match args.revision {
        None | Some(1) => {}
        Some(0) => anyhow::bail!("-r 0: revision 0 filesystems are not supported"),
        Some(r) => anyhow::bail!("bad revision level - {r}"),
    }
    let profile: Profile = args
        .fs_type
        .parse()
        .map_err(|e: String| anyhow::anyhow!(e))?;

    let mut params = Params::new(profile);
    params.block_size = args
        .block_size
        .as_deref()
        .map(|b| {
            parse_bytes(b)
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| anyhow::anyhow!("invalid block size - {b}"))
        })
        .transpose()?;
    params.sector_size = args.sector_size;
    params.inode_size = args.inode_size;
    params.inodes_count = args.inodes_count;
    params.inode_ratio = args
        .inode_ratio
        .as_deref()
        .map(|i| {
            parse_bytes(i)
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| anyhow::anyhow!("invalid inode ratio {i} (min 1024/max 67108864)"))
        })
        .transpose()?;
    params.reserved_percent = args.reserved_percent;
    params.label = args.label;
    params.blocks_per_group = args.blocks_per_group;
    params.cluster_size = args.cluster_size.as_deref().map(parse_cluster_size).transpose()?;
    params.flex_bg_size = args.flex_bg_size;
    params.usage_types = args.usage_types.clone();
    if let Some(types) = args.usage_types.as_deref() {
        for t in types.split(',').filter(|t| !t.is_empty()) {
            if !mkfs_ext4::params::is_usage_type(t) {
                eprintln!("\nWarning: the fs_type {t} is not defined in mke2fs.conf\n");
            }
        }
    }
    let mut features: Vec<String> = args.features.clone();
    if args.journal {
        features.insert(0, "has_journal".into());
    }
    params.mkfs_time = args.mkfs_time;
    params.lazy_itable_init = args.lazy_itable_init;
    params.zeroed_medium = args.zeroed_medium;
    params.mmp_update_interval = args.mmp_update_interval;
    if let Some(v) = args.e2fsprogs.as_deref() {
        params.e2fsprogs = E2fsprogs::parse(v)
            .ok_or_else(|| anyhow::anyhow!("--e2fsprogs {v}: not an e2fsprogs release from 1.47 on"))?;
    }
    if let Some(u) = args.uuid.as_deref() {
        params.uuid = Some(parse_uuid(u)?);
    }
    apply_extended(&args.extended, &mut params)?;
    if params.mmp_update_interval.is_some() {
        // Asking for an interval is asking for the fence.
        features.push("mmp".into());
    }
    if !features.is_empty() {
        params.feature_spec = Some(features.join(","));
    }
    params.journal = if args.no_journal {
        JournalSize::None
    } else {
        match args.journal_options.as_deref() {
            None => JournalSize::Default,
            Some(j) => parse_journal_options(j, &mut params)?,
        }
    };

    // The size asked for, if any, before the device is opened: `mke2fs -n`
    // with a size never opens the device, and a missing image file is created
    // at that size.
    let asked = args
        .blocks_count
        .as_deref()
        .map(|arg| requested_bytes(arg, params.block_size))
        .transpose()?;

    if args.dry_run {
        // Read-only, and only to learn the size and sector: a file that does
        // not exist yet is previewed at the size asked for.
        let device = match FileDevice::open_read_only(&args.device).await {
            Ok(d) => Some(d),
            Err(_) if asked.is_some() && !std::path::Path::new(&args.device).exists() => None,
            Err(e) => anyhow::bail!("cannot open {}: {e}", args.device),
        };
        let size = match (asked, &device) {
            (Some(size), Some(d)) if size > d.size() && is_block_device(&args.device) => {
                anyhow::bail!(
                    "Filesystem larger than apparent device size: {size} bytes asked for, \
                     {} holds {}",
                    args.device,
                    d.size()
                )
            }
            (Some(size), _) => size,
            (None, Some(d)) => page_rounded(d.size()),
            (None, None) => unreachable!("a missing device without a size is refused above"),
        };
        let sector = device.as_ref().map_or(512, |d| d.logical_sector_size());
        return preview(profile, &params, size, sector);
    }

    // A regular file is created, or grown, to the size asked for, as
    // `mke2fs` creates it (`O_CREAT`) and then writes past its end. A block
    // device is never grown: asking for more than it holds is refused below.
    if let Some(size) = asked {
        match std::fs::metadata(&args.device) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !args.quiet {
                    println!("Creating regular file {}", args.device);
                }
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&args.device)
                    .and_then(|f| f.set_len(size))
                    .map_err(|e| anyhow::anyhow!("cannot create {}: {e}", args.device))?;
            }
            Ok(m) if m.is_file() && m.len() < size => {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&args.device)
                    .and_then(|f| f.set_len(size))
                    .map_err(|e| anyhow::anyhow!("cannot extend {}: {e}", args.device))?;
            }
            _ => {}
        }
    } else if !std::path::Path::new(&args.device).exists() {
        anyhow::bail!(
            "The file {} does not exist and no size was specified.",
            args.device
        );
    }

    // Open before sizing: a block device reports its size, and a caller asking
    // for a block count wants a filesystem that large inside it.
    #[cfg(target_os = "linux")]
    let opened = FileDevice::open_exclusive(&args.device).await;
    #[cfg(not(target_os = "linux"))]
    let opened = FileDevice::open(&args.device).await;
    let device = opened.map_err(|e| {
        anyhow::anyhow!("cannot open {}: {e}", args.device)
    })?;

    // One size for the format, and the format sees only that much of the
    // device (#46): it plans from the device's size, so the bound is what
    // keeps every byte past the filesystem untouched.
    let size = asked.unwrap_or_else(|| page_rounded(device.size()));
    if size > device.size() {
        anyhow::bail!(
            "Filesystem larger than apparent device size: {size} bytes asked for, \
             {} holds {}",
            args.device,
            device.size()
        );
    }
    let device = Prefix::new(device, size)?;

    let report = format(&device, &params).await?;

    if !args.quiet {
        println!("Creating filesystem with {} {}-byte blocks and {} inodes",
            report.blocks_count, report.block_size, report.inodes_count);
        println!("Filesystem UUID: {}", report.uuid_string());
        if !report.label.is_empty() {
            println!("Filesystem label: {}", report.label);
        }
        println!("Block groups: {}", report.group_count);
        if report.journal_blocks > 0 {
            println!(
                "Journal: {} blocks ({} KiB)",
                report.journal_blocks,
                report.journal_blocks as u64 * report.block_size as u64 / 1024
            );
        } else {
            println!("Journal: none");
        }
        println!("Free blocks: {}", report.free_blocks_count);
        println!("done");
    }

    Ok(())
}

/// Whether `path` is a block device (only those are refused a size past their
/// end: a regular file is grown to it).
fn is_block_device(path: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        std::fs::metadata(path).map(|m| m.file_type().is_block_device()).unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// `mkfs-ext4 -n`: the geometry a format would lay down, and nothing written.
fn preview(profile: Profile, params: &Params, size: u64, sector: u32) -> anyhow::Result<()> {
    // The device's sector is a floor, as `format` takes it.
    let mut params = params.clone();
    params.sector_size = Some(params.sector_size.unwrap_or(0).max(sector));
    let geom = mkfs_ext4::layout::Geometry::compute(size, &params)?;
    println!("Filesystem type:      {}", profile.name());
    println!("Block size:           {}", geom.block_size);
    println!("Blocks:               {}", geom.blocks_count);
    println!("Inodes:               {}", geom.inodes_count);
    println!("Block groups:         {}", geom.group_count);
    println!("Blocks per group:     {}", geom.blocks_per_group);
    if geom.cluster_ratio() > 1 {
        println!("Cluster size:         {}", 1024u64 << geom.log_cluster_size);
        println!("Clusters per group:   {}", geom.clusters_per_group);
    }
    println!("Inodes per group:     {}", geom.inodes_per_group);
    println!("Reserved GDT blocks:  {}", geom.reserved_gdt_blocks);
    println!("Features:             {}", geom.features.to_spec());
    println!("\nNothing was written (-n).");
    Ok(())
}

impl Args {
    /// The first `mke2fs` flag given that this formatter does not support.
    fn unsupported(&self) -> Option<&'static str> {
        [
            (self.badblocks_scan > 0, "-c (scan for bad blocks)"),
            (self.badblocks_file.is_some(), "-l (read the bad blocks list)"),
            (self.root_directory.is_some(), "-d (populate from a directory)"),
            (self.last_mounted.is_some(), "-M (last mounted directory)"),
            (self.creator_os.is_some(), "-o (creator OS)"),
            (self.super_only, "-S (write superblock and descriptors only)"),
            (self.undo_file.is_some(), "-z (undo file)"),
        ]
        .into_iter()
        .find_map(|(given, flag)| given.then_some(flag))
    }
}

/// `mke2fs -E`, the options this formatter carries out. Anything else is
/// refused by name rather than ignored.
fn apply_extended(opts: &[String], params: &mut Params) -> anyhow::Result<()> {
    for opt in opts.iter().flat_map(|o| o.split(',')).filter(|o| !o.is_empty()) {
        let (key, value) = match opt.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (opt, None),
        };
        let flag = |v: Option<&str>| -> anyhow::Result<bool> {
            match v {
                None => Ok(true),
                Some(v) => strtoull(v)
                    .filter(|(_, rest)| rest.is_empty())
                    .map(|(n, _)| n != 0)
                    .ok_or_else(|| anyhow::anyhow!("Invalid {key} parameter: {v}")),
            }
        };
        let number = |v: Option<&str>| -> anyhow::Result<u64> {
            v.and_then(strtoull)
                .filter(|(_, rest)| rest.is_empty())
                .map(|(n, _)| n)
                .ok_or_else(|| anyhow::anyhow!("Invalid {key} parameter: {}", v.unwrap_or("")))
        };
        match key {
            "lazy_itable_init" => params.lazy_itable_init = flag(value)?,
            // Without a zeroed medium the journal body is always written, which
            // is lazy_journal_init=0.
            "lazy_journal_init" if !flag(value)? => {}
            "assume_storage_prezeroed" => {
                if flag(value)? {
                    params.zeroed_medium = true;
                    params.lazy_itable_init = true;
                }
            }
            // This formatter never discards: the filesystem written is the
            // same either way.
            "discard" | "nodiscard" => {}
            "first_meta_bg" => {
                params.first_meta_bg = Some(
                    u32::try_from(number(value)?)
                        .map_err(|_| anyhow::anyhow!("Invalid first_meta_bg: {opt}"))?,
                )
            }
            "mmp_update_interval" => {
                params.mmp_update_interval = Some(
                    u16::try_from(number(value)?)
                        .map_err(|_| anyhow::anyhow!("Invalid mmp_update_interval: {opt}"))?,
                )
            }
            "hash_seed" => {
                let v = value.unwrap_or("");
                params.hash_seed = Some(
                    *uuid::Uuid::parse_str(v)
                        .map_err(|_| anyhow::anyhow!("Invalid hash seed: {v}"))?
                        .as_bytes(),
                )
            }
            _ => anyhow::bail!("-E {opt}: this extended option is not supported by this formatter"),
        }
    }
    Ok(())
}

/// `mke2fs -J`: `size=` in MiB (`parse_journal_opts`, `jsize_to_blks`). A
/// bare number is this formatter's own form, a size in blocks, 0 for none.
fn parse_journal_options(opts: &str, params: &mut Params) -> anyhow::Result<JournalSize> {
    if let Some((n, "")) = strtoull(opts) {
        return Ok(match n {
            0 => JournalSize::None,
            n => JournalSize::Blocks(
                u32::try_from(n).map_err(|_| anyhow::anyhow!("invalid journal size {opts}"))?,
            ),
        });
    }
    let mut size = JournalSize::Default;
    for opt in opts.split(',').filter(|o| !o.is_empty()) {
        match opt.split_once('=') {
            Some(("size", v)) => {
                let mb = strtoull(v)
                    .filter(|(_, rest)| rest.is_empty())
                    .and_then(|(n, _)| u32::try_from(n).ok())
                    .ok_or_else(|| anyhow::anyhow!("Invalid journal size: {v}"))?;
                size = JournalSize::Megabytes(mb);
            }
            _ => anyhow::bail!("-J {opt}: this journal option is not supported by this formatter"),
        }
    }
    // `-J` asks for a journal, as `-j` does.
    let spec = params.feature_spec.take();
    params.feature_spec = Some(match spec {
        Some(s) => format!("has_journal,{s}"),
        None => "has_journal".into(),
    });
    Ok(size)
}
