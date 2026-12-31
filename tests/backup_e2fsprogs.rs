//! A damaged primary recovered from its backup, beside real `e2fsck` (#86).
//!
//! The recipe the issue was filed with: a file on the volume, the primary
//! group descriptors or superblock zeroed, and a repair. `e2fsck -fy` takes
//! both from a backup and keeps the file. So must `fsck-ext4 -fy`, on
//! filesystems of ours and of `mke2fs`, and real `e2fsck -fn` must then find
//! nothing wrong.
//!
//! Needs `mke2fs`, `debugfs` and `e2fsck` (e2fsprogs 1.47 or later) on the
//! host, and nothing else: no root, no mount. Without them the tests say so
//! and pass.

#![cfg(feature = "cli")]

use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const MIB: u64 = 1024 * 1024;

fn have_e2fsprogs() -> bool {
    if ["mke2fs", "debugfs", "e2fsck"]
        .iter()
        .all(|tool| Command::new(tool).arg("-V").output().is_ok())
    {
        return true;
    }
    eprintln!("mke2fs / debugfs / e2fsck not found: skipping the e2fsprogs differential test");
    false
}

fn run(tool: &str, args: &[&str], image: &Path) -> (i32, String) {
    let out = Command::new(tool).args(args).arg(image).output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn fsck(args: &[&str], image: &Path) -> (i32, String) {
    run(env!("CARGO_BIN_EXE_fsck-ext4"), args, image)
}

/// A 256 MiB filesystem made by `tool` with `args`, `proof` written to it.
fn volume(dir: &Path, tool: &str, args: &[&str], proof: &[u8]) -> PathBuf {
    let img = dir.join("base.img");
    std::fs::File::create(&img).unwrap().set_len(256 * MIB).unwrap();
    let (code, text) = run(tool, args, &img);
    assert_eq!(code, 0, "{tool} {args:?}:\n{text}");
    let file = dir.join("proof");
    std::fs::write(&file, proof).unwrap();
    let (code, text) = run("debugfs", &["-w", "-R", &format!("write {} proof", file.display())], &img);
    assert_eq!(code, 0, "{text}");
    img
}

fn copy(img: &Path, name: &str) -> PathBuf {
    let to = img.with_file_name(name);
    std::fs::copy(img, &to).unwrap();
    to
}

fn proof_of(img: &Path) -> Vec<u8> {
    let out = img.with_extension("proof");
    let _ = std::fs::remove_file(&out);
    run("debugfs", &["-R", &format!("dump proof {}", out.display())], img);
    std::fs::read(&out).unwrap_or_default()
}

/// Zero each (offset, length) of the image.
fn damage(img: &Path, ranges: &[(u64, usize)]) {
    let file = std::fs::OpenOptions::new().write(true).open(img).unwrap();
    for &(at, len) in ranges {
        file.write_at(&vec![0u8; len], at).unwrap();
    }
}

/// `ours` repairs to exit 1; then both checkers find nothing, and the file
/// is what was written.
fn repaired(what: &str, args: &[&str], img: &Path, proof: &[u8]) -> String {
    let (code, said) = fsck(args, img);
    assert_eq!(code, 1, "{what}: {args:?}:\n{said}");
    let (code, text) = run("e2fsck", &["-fn"], img);
    assert_eq!(code, 0, "{what}: e2fsck after our repair:\n{text}\nours:\n{said}");
    let (code, text) = fsck(&["-fn"], img);
    assert_eq!(code, 0, "{what}: ours after our repair:\n{text}");
    assert!(proof_of(img) == proof, "{what}: the file changed\n{said}");
    said
}

#[test]
fn a_damaged_primary_keeps_every_file() {
    if !have_e2fsprogs() {
        return;
    }
    let proof: Vec<u8> = (0..3_000_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    let ours = env!("CARGO_BIN_EXE_mkfs-ext4");
    let makers: [(&str, &[&str], u64); 5] = [
        (ours, &["-q", "-b", "1024"], 1024),
        (ours, &["-q", "-b", "4096"], 4096),
        ("mke2fs", &["-q", "-F", "-t", "ext4", "-b", "1024"], 1024),
        ("mke2fs", &["-q", "-F", "-t", "ext4", "-b", "4096"], 4096),
        ("mke2fs", &["-q", "-F", "-t", "ext3", "-b", "1024"], 1024),
    ];
    for (tool, args, block) in makers {
        let tmp = tempfile::tempdir().unwrap();
        let base = volume(tmp.path(), tool, args, &proof);
        let table = 2048.max(block);
        let cases: [(&str, &[(u64, usize)]); 4] = [
            ("group 0's descriptor", &[(table, 64)]),
            ("the descriptor block", &[(table, block as usize)]),
            ("the superblock", &[(1024, 1024)]),
            ("superblock and descriptors", &[(1024, 1024), (table, block as usize)]),
        ];
        for (name, ranges) in cases {
            let what = format!("{tool} {args:?}, {name}");
            let bad = copy(&base, "bad.img");
            damage(&bad, ranges);

            // The reference: e2fsck recovers this.
            let theirs = copy(&bad, "theirs.img");
            let (code, text) = run("e2fsck", &["-fy"], &theirs);
            assert_eq!(code, 1, "{what}: e2fsck:\n{text}");
            assert!(proof_of(&theirs) == proof, "{what}: e2fsck lost the file");

            // -fn says so, with e2fsck's exit, and writes nothing.
            let before = std::fs::read(&bad).unwrap();
            let (code, text) = fsck(&["-fn"], &bad);
            assert_eq!(code, 4, "{what}:\n{text}");
            assert!(text.contains("using the backup at block"), "{what}:\n{text}");
            assert!(std::fs::read(&bad).unwrap() == before, "{what}: -fn wrote");

            repaired(&what, &["-fy"], &copy(&bad, "ours.img"), &proof);
            // By name, as `e2fsck -b` takes it: group 1's backup.
            let backup = if block == 1024 { "8193" } else { "32768" };
            repaired(&what, &["-fy", "-b", backup], &copy(&bad, "named.img"), &proof);

            // -p stops, and what it leaves e2fsck still recovers.
            let (code, text) = fsck(&["-p"], &bad);
            let expect = if ranges[0].0 == 1024 { 8 } else { 4 };
            assert_eq!(code, expect, "{what}: -p:\n{text}");
            let (code, text) = run("e2fsck", &["-fy"], &bad);
            assert_eq!(code, 1, "{what}: e2fsck after our -p:\n{text}");
            assert!(proof_of(&bad) == proof, "{what}: lost after our -p");
        }
    }
}

/// A journal still to be replayed when the descriptors are lost: the backup
/// superblock does not say so, and the log is replayed all the same.
#[test]
fn a_pending_journal_is_replayed_through_the_backup() {
    if !have_e2fsprogs() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let ours = env!("CARGO_BIN_EXE_mkfs-ext4");
    let mut proof = vec![b'a'; 20_000];
    let base = volume(tmp.path(), ours, &["-q", "-b", "1024"], &proof);
    let out = Command::new("debugfs").args(["-R", "bmap proof 0"]).arg(&base).output().unwrap();
    let block = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let logged = tmp.path().join("logged");
    std::fs::write(&logged, [b'J'; 1024]).unwrap();
    let script = tmp.path().join("script");
    std::fs::write(&script, format!("jo\njw -b {block} {}\njc\n", logged.display())).unwrap();
    let (code, text) = run("debugfs", &["-w", "-f", script.to_str().unwrap()], &base);
    assert_eq!(code, 0, "{text}");
    proof[..1024].fill(b'J');

    damage(&base, &[(2048, 64)]);
    let theirs = copy(&base, "theirs.img");
    let (code, text) = run("e2fsck", &["-fy"], &theirs);
    assert_eq!(code, 1, "e2fsck:\n{text}");
    assert!(proof_of(&theirs) == proof, "e2fsck:\n{text}");

    let said = repaired("journal", &["-fy"], &copy(&base, "ours.img"), &proof);
    assert!(said.contains("recovering journal"), "{said}");
}
