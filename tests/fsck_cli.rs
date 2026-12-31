//! `fsck-ext4`'s command line against `e2fsck`'s (#8).
//!
//! The owner's rule on #6: scripts written for `e2fsck` must work unchanged.
//! So `-p`/`-a`, `-C fd` and `-t` work; `e2fsck`'s flags this checker cannot
//! honour are refused with its usage exit, 16; an option conflict is its
//! `fatal_error`, 8; and no usage error ever exits 2, which to an `e2fsck`
//! caller means "errors corrected, reboot".

#![cfg(feature = "cli")]

use std::path::Path;
use std::process::{Command, Output};
use std::os::unix::fs::FileExt;

use mkfs_ext4::device::FileDevice;
use mkfs_ext4::format::format;
use mkfs_ext4::fs::Filesystem;
use mkfs_ext4::params::{Params, Profile};
use mkfs_ext4::structs::superblock::ino;
use mkfs_ext4::structs::superblock::{Superblock, SUPERBLOCK_LEN};

const MIB: u64 = 1024 * 1024;

async fn image(dir: &Path) -> String {
    let path = dir.join("fs.img");
    let dev = FileDevice::create(&path, 16 * MIB).await.unwrap();
    format(&dev, &Params::new(Profile::Ext4)).await.unwrap();
    path.to_str().unwrap().to_string()
}

fn fsck(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fsck-ext4"))
        .args(args)
        .output()
        .unwrap()
}

fn code(out: &Output) -> i32 {
    out.status.code().unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn usage_errors_exit_16_never_2() {
    for args in [
        &["-Q", "x"][..],
        &[][..],
        &["--no-such-flag", "x"][..],
        &["-C"][..],
        &["-b", "first", "x"][..],
        &["-b", "8193", "-B", "1000", "x"][..],
    ] {
        let out = fsck(args);
        assert_eq!(code(&out), 16, "{args:?}\n{}", text(&out));
    }
}

#[test]
fn help_and_version_exit_0() {
    for args in [&["--help"][..], &["-h"][..], &["-V"][..], &["--version"][..]] {
        let out = fsck(args);
        assert_eq!(code(&out), 0, "{args:?}\n{}", text(&out));
    }
}

#[tokio::test]
async fn unsupported_e2fsck_flags_are_refused_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(dir.path()).await;
    for (args, flag) in [
        (&["-B", "4096"][..], "-B"),
        (&["-c"][..], "-c"),
        (&["-cc"][..], "-c"),
        (&["-fD"][..], "-D"),
        (&["-E", "discard"][..], "-E"),
        (&["-j", "/dev/journal"][..], "-j"),
        (&["-k"][..], "-k"),
        (&["-l", "bad.txt"][..], "-l"),
        (&["-L", "bad.txt"][..], "-L"),
        (&["-z", "undo"][..], "-z"),
    ] {
        let mut all = args.to_vec();
        all.push(&img);
        let out = fsck(&all);
        assert_eq!(code(&out), 16, "{args:?}\n{}", text(&out));
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(&format!("{flag} (")), "{args:?}\n{}", text(&out));
        assert!(err.contains("not supported"), "{args:?}\n{}", text(&out));
    }
}

#[tokio::test]
async fn conflicting_modes_exit_8_as_e2fsck_does() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(dir.path()).await;
    for args in [&["-n", "-y"][..], &["-p", "-n"][..], &["-a", "-y"][..], &["-py"][..]] {
        let mut all = args.to_vec();
        all.push(&img);
        let out = fsck(&all);
        assert_eq!(code(&out), 8, "{args:?}\n{}", text(&out));
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("Only one of the options -p/-a, -n or -y may be specified."),
            "{args:?}\n{}",
            text(&out)
        );
    }
}

/// What boot tooling runs: `fsck -a`, `systemd-fsck`'s `-a -C fd`, and the
/// usual hand-typed forms.
#[tokio::test]
async fn preen_progress_and_timing_work_on_a_clean_filesystem() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(dir.path()).await;
    for args in [
        &["-p"][..],
        &["-a"][..],
        &["-a", "-C", "0"][..],
        &["-pC0"][..],
        &["-p", "-C", "-1"][..],
        &["-pf"][..],
        &["-fy"][..],
        &["-fn"][..],
        &["-t"][..],
        &["-ptt"][..],
    ] {
        let mut all = args.to_vec();
        all.push(&img);
        let out = fsck(&all);
        assert_eq!(code(&out), 0, "{args:?}\n{}", text(&out));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("blocks"), "{args:?}\n{}", text(&out));
        assert_eq!(
            stdout.contains("time:"),
            args.iter().any(|a| a.contains('t')),
            "{args:?}\n{}",
            text(&out)
        );
    }
}

#[tokio::test]
async fn preen_repairs_a_wrong_link_count_and_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(dir.path()).await;
    {
        let fs = Filesystem::open(FileDevice::open(&img).await.unwrap()).await.unwrap();
        let mut root = fs.read_inode(ino::ROOT).await.unwrap();
        root.links_count = 99;
        fs.write_inode(ino::ROOT, &root).await.unwrap();
    }
    let out = fsck(&["-pf", &img]);
    assert_eq!(code(&out), 1, "{}", text(&out));
    let out = fsck(&["-fn", &img]);
    assert_eq!(code(&out), 0, "after preen:\n{}", text(&out));
}

/// What real `e2fsck -p` 1.47.3 halts on: an extent past the end of the
/// filesystem (lost+found's first extent start, `i_block[5]`).
async fn spoil_an_extent(img: &str) {
    let fs = Filesystem::open(FileDevice::open(img).await.unwrap()).await.unwrap();
    let mut lf = fs.read_inode(11).await.unwrap();
    lf.block[20..24].copy_from_slice(&9_999_999u32.to_le_bytes());
    fs.write_inode(11, &lf).await.unwrap();
}

/// Group 0's descriptor checksum spoilt, the table written without the
/// restamp a flush would do.
async fn spoil_a_descriptor_checksum(img: &str) {
    let mut fs = Filesystem::open(FileDevice::open(img).await.unwrap()).await.unwrap();
    fs.group_descs_mut()[0].checksum ^= 0xffff;
    let sb = fs.superblock().clone();
    let desc_size = sb.desc_size() as usize;
    let mut raw = vec![0u8; sb.gdt_blocks() as usize * sb.block_size() as usize];
    for (g, d) in fs.group_descs().iter().enumerate() {
        d.encode_into(&mut raw[g * desc_size..], desc_size);
    }
    let gdt_block = if sb.block_size() == 1024 { 2 } else { 1 };
    fs.write_block(gdt_block, &raw).await.unwrap();
}

async fn set_root_links(img: &str, links: u16) {
    let fs = Filesystem::open(FileDevice::open(img).await.unwrap()).await.unwrap();
    let mut root = fs.read_inode(ino::ROOT).await.unwrap();
    root.links_count = links;
    fs.write_inode(ino::ROOT, &root).await.unwrap();
}

#[tokio::test]
async fn preen_stops_on_what_needs_a_person_and_exits_4() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(dir.path()).await;
    spoil_an_extent(&img).await;
    let out = fsck(&["-fa", "-C", "0", &img]);
    assert_eq!(code(&out), 4, "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(&format!(
            "{img}: UNEXPECTED INCONSISTENCY; RUN fsck MANUALLY.\n\t(i.e., without -a or -p options)"
        )),
        "{}",
        text(&out)
    );
}

/// `e2fsck -p` restamps a bad descriptor checksum rather than halting
/// (1.47.3; #18): so does preen here.
#[tokio::test]
async fn preen_restamps_a_descriptor_checksum() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(dir.path()).await;
    spoil_a_descriptor_checksum(&img).await;
    let out = fsck(&["-a", &img]);
    assert_eq!(code(&out), 1, "{}", text(&out));
    let out = fsck(&["-fn", &img]);
    assert_eq!(code(&out), 0, "after preen:\n{}", text(&out));
}

#[tokio::test]
async fn a_corrupt_primary_checksum_is_read_only_then_repaired_with_a_valid_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("checksum.img");
    let dev = FileDevice::create(&path, 256 * MIB).await.unwrap();
    let mut params = Params::new(Profile::Ext4);
    params.block_size = Some(4096);
    format(&dev, &params).await.unwrap();
    drop(dev);
    let img = path.to_str().unwrap();
    let file = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
    let mut original = [0u8; SUPERBLOCK_LEN];
    file.read_at(&mut original, 1024).unwrap();
    let mut damaged = original;
    damaged[0x3a] = 0;
    damaged[0x3b] = 0;
    file.write_at(&damaged, 1024).unwrap();

    let out = fsck(&["-fn", img]);
    assert_eq!(code(&out), 4, "{}", text(&out));
    assert!(text(&out).contains("superblock checksum"), "{}", text(&out));
    let mut after_no = [0u8; SUPERBLOCK_LEN];
    file.read_at(&mut after_no, 1024).unwrap();
    assert_eq!(after_no, damaged);

    let out = fsck(&["-fy", img]);
    assert_eq!(code(&out), 1, "{}", text(&out));
    assert!(text(&out).contains("FIXED [pass 0] superblock checksum"), "{}", text(&out));
    let mut repaired = [0u8; SUPERBLOCK_LEN];
    file.read_at(&mut repaired, 1024).unwrap();
    let sb = Superblock::decode(&repaired).unwrap();
    assert!(sb.verify_checksum(&repaired));
    let out = fsck(&["-fn", img]);
    assert_eq!(code(&out), 0, "{}", text(&out));

    // A bad backup must not license restamping the primary: -y leaves the
    // damaged bytes alone and reports that recovery needs another tool.
    let mut damaged_again = repaired;
    damaged_again[0x3a] = 0;
    damaged_again[0x3b] = 0;
    file.write_at(&damaged_again, 1024).unwrap();
    let backup_at = sb.blocks_per_group as u64 * sb.block_size() as u64;
    let mut backup_csum_byte = [0u8; 1];
    file.read_at(&mut backup_csum_byte, backup_at + 0x3fc).unwrap();
    backup_csum_byte[0] ^= 0xff;
    file.write_at(&backup_csum_byte, backup_at + 0x3fc).unwrap();
    let out = fsck(&["-fy", img]);
    assert_eq!(code(&out), 4, "{}", text(&out));
    let mut after_refusal = [0u8; SUPERBLOCK_LEN];
    file.read_at(&mut after_refusal, 1024).unwrap();
    assert_eq!(after_refusal, damaged_again);
}

/// Real `e2fsck`, run as a script runs it: stdin closed, no terminal.
/// `None` where it is not installed.
fn e2fsck(args: &[&str]) -> Option<Output> {
    Command::new("e2fsck").args(args).output().ok()
}

async fn state_of(img: &str) -> u16 {
    let fs = Filesystem::open(FileDevice::open(img).await.unwrap()).await.unwrap();
    fs.superblock().state
}

/// #18: every case above, side by side with real `e2fsck` on copies of the
/// same image. Equal where the command line matches; where it does not on
/// purpose or pending a decision, the difference is pinned here so a change
/// on either side is seen. Skipped where `e2fsck` is not installed.
#[tokio::test]
async fn the_command_line_matches_real_e2fsck() {
    if e2fsck(&["-V"]).is_none() {
        eprintln!("e2fsck not found: skipping the e2fsck command-line comparison");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let base = image(dir.path()).await;
    let copy = |name: &str| {
        let to = dir.path().join(name);
        std::fs::copy(&base, &to).unwrap();
        to.to_str().unwrap().to_string()
    };
    let both = |args: &[&str], img: Option<&str>| {
        let mut all = args.to_vec();
        let (ours_img, theirs_img);
        if let Some(img) = img {
            ours_img = copy(&format!("ours-{img}.img"));
            theirs_img = copy(&format!("theirs-{img}.img"));
            let mut o = all.clone();
            o.push(&ours_img);
            all.push(&theirs_img);
            (fsck(&o), e2fsck(&all).unwrap())
        } else {
            (fsck(&all), e2fsck(&all).unwrap())
        }
    };
    let same_code = |args: &[&str], img: Option<&str>| {
        let (ours, theirs) = both(args, img);
        assert_eq!(
            code(&ours),
            code(&theirs),
            "{args:?}\nours: {}\ne2fsck: {}",
            text(&ours),
            text(&theirs)
        );
        (ours, theirs)
    };

    // Usage errors: 16 from both.
    for args in [&["-Q", "x"][..], &[][..], &["--no-such-flag", "x"][..], &["-C"][..]] {
        let (ours, _) = same_code(args, None);
        assert_eq!(code(&ours), 16);
    }
    // Mode conflicts: 8 and the same sentence.
    for args in [&["-n", "-y"][..], &["-p", "-n"][..], &["-a", "-y"][..], &["-py"][..]] {
        let (ours, theirs) = same_code(args, Some("conflict"));
        assert_eq!(code(&ours), 8);
        for out in [&ours, &theirs] {
            assert!(
                String::from_utf8_lossy(&out.stderr)
                    .contains("Only one of the options -p/-a, -n or -y may be specified."),
                "{}",
                text(out)
            );
        }
    }
    // A clean filesystem: 0 from both in every mode a script uses.
    for args in [
        &["-p"][..],
        &["-a"][..],
        &["-a", "-C", "0"][..],
        &["-pC0"][..],
        &["-p", "-C", "-1"][..],
        &["-pf"][..],
        &["-fy"][..],
        &["-fn"][..],
        &["-ptt"][..],
    ] {
        let (ours, _) = same_code(args, Some("clean"));
        assert_eq!(code(&ours), 0);
    }
    let (ours, _) = same_code(&["-V"], None);
    assert_eq!(code(&ours), 0);

    // Pinned differences. e2fsck has no -h/--help/--version (usage, 16);
    // ours answers them. With no mode and no terminal e2fsck refuses ("need
    // terminal for interactive repairs", 8); ours, which never asks, checks
    // read-only.
    for args in [&["-h"][..], &["--help"][..], &["--version"][..]] {
        let (ours, theirs) = both(args, None);
        assert_eq!((code(&ours), code(&theirs)), (0, 16), "{args:?}");
    }
    let (ours, theirs) = both(&["-t"], Some("no-mode"));
    assert_eq!((code(&ours), code(&theirs)), (0, 8), "{}", text(&theirs));

    // A wrong link count: preen repairs it, 1 from both, then both clean.
    set_root_links(&base, 99).await;
    let ours_img = copy("links-ours.img");
    let theirs_img = copy("links-theirs.img");
    let (ours, theirs) = (fsck(&["-pf", &ours_img]), e2fsck(&["-pf", &theirs_img]).unwrap());
    assert_eq!((code(&ours), code(&theirs)), (1, 1), "ours: {}\ne2fsck: {}", text(&ours), text(&theirs));
    for img in [&ours_img, &theirs_img] {
        assert_eq!(code(&fsck(&["-fn", img])), 0, "{img}");
        assert_eq!(code(&e2fsck(&["-fn", img]).unwrap()), 0, "{img}");
    }
    set_root_links(&base, 3).await;

    // An extent past the end: preen halts, 4 and the same two lines from
    // both, and both record the errors in s_state.
    let clean = copy("pristine.img");
    spoil_an_extent(&base).await;
    let ours_img = copy("extent-ours.img");
    let theirs_img = copy("extent-theirs.img");
    let (ours, theirs) = (
        fsck(&["-fa", "-C", "0", &ours_img]),
        e2fsck(&["-fa", "-C", "0", &theirs_img]).unwrap(),
    );
    assert_eq!((code(&ours), code(&theirs)), (4, 4), "ours: {}\ne2fsck: {}", text(&ours), text(&theirs));
    for (out, img) in [(&ours, &ours_img), (&theirs, &theirs_img)] {
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(&format!(
                "{img}: UNEXPECTED INCONSISTENCY; RUN fsck MANUALLY.\n\t(i.e., without -a or -p options)"
            )),
            "{}",
            text(out)
        );
    }
    let error_fs = mkfs_ext4::structs::superblock::state::ERROR_FS;
    assert_eq!(state_of(&ours_img).await & error_fs, state_of(&theirs_img).await & error_fs);
    assert_ne!(state_of(&ours_img).await & error_fs, 0);
    std::fs::copy(&clean, &base).unwrap();

    // A bad descriptor checksum: preen repairs it in both and both are clean
    // after. Pinned: e2fsck 1.47.3 exits 0 for this repair in every mode
    // (and 0 for -n, which reports it IGNORED); ours counts it, 1 and 4.
    spoil_a_descriptor_checksum(&base).await;
    for (args, ours_code) in [(&["-a"][..], 1), (&["-fy"][..], 1), (&["-fn"][..], 4)] {
        let (ours, theirs) = both(args, Some("desc"));
        assert_eq!(
            (code(&ours), code(&theirs)),
            (ours_code, 0),
            "{args:?}\nours: {}\ne2fsck: {}",
            text(&ours),
            text(&theirs)
        );
    }
    let ours_img = copy("desc-ours.img");
    let theirs_img = copy("desc-theirs.img");
    assert_eq!(code(&fsck(&["-a", &ours_img])), 1);
    assert_eq!(code(&e2fsck(&["-a", &theirs_img]).unwrap()), 0);
    for img in [&ours_img, &theirs_img] {
        assert_eq!(code(&fsck(&["-fn", img])), 0, "{img}");
        assert_eq!(code(&e2fsck(&["-fn", img]).unwrap()), 0, "{img}");
    }
}
