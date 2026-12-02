//! `-O fast_commit` against real `mke2fs` (#21).
//!
//! `mke2fs -O fast_commit` puts a fast-commit area of a 64th of the default
//! journal after the log, inside the journal inode: `s_maxlen` covers both
//! and `s_num_fc_blks` names the area, with no journal feature set. The
//! formatter used to set the superblock flag with no area behind it. Here the
//! same size is formatted by both, and their structure, journal geometry and
//! free counts must agree, and `e2fsck -fn` must find ours clean.
//!
//! Needs `mke2fs`, `dumpe2fs` and `e2fsck` on the host; without them the test
//! says so and passes.

#![cfg(feature = "std")]

use std::path::Path;
use std::process::Command;

use mkfs_ext4::compare::{compare, CompareOptions};
use mkfs_ext4::device::FileDevice;
use mkfs_ext4::format::format;
use mkfs_ext4::fs::Filesystem;
use mkfs_ext4::params::{E2fsprogs, JournalSize, Params, Profile};

const MIB: u64 = 1024 * 1024;

fn have(tool: &str) -> bool {
    Command::new(tool).arg("-V").output().is_ok()
}

/// `dumpe2fs -h` lines that describe the journal and what it leaves free.
fn journal_lines(img: &Path) -> Vec<String> {
    let out = Command::new("dumpe2fs").arg("-h").arg(img).output().unwrap();
    assert!(out.status.success(), "dumpe2fs: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| {
            [
                "Filesystem features",
                "Journal features",
                "Total journal size",
                "Total journal blocks",
                "Max transaction length",
                "Fast commit length",
                "Free blocks",
                "Overhead clusters",
                "Journal start",
            ]
            .iter()
            .any(|k| l.starts_with(k))
        })
        .map(str::to_string)
        .collect()
}


/// The release of the host's `mke2fs`, so ours formats as it does where
/// releases differ (#28).
fn host_release() -> E2fsprogs {
    let out = Command::new("mke2fs").arg("-V").output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    E2fsprogs::parse(&text).unwrap_or_default()
}

#[tokio::test]
async fn fast_commit_lays_out_the_journal_as_mke2fs_does() {
    if !(have("mke2fs") && have("e2fsck")) || Command::new("dumpe2fs").arg("-V").output().is_err() {
        eprintln!("e2fsprogs not found: skipping the fast_commit differential test");
        return;
    }
    // 4 MiB: 1 KiB blocks, a 1024-block journal and 16 fast-commit blocks;
    // 64 MiB: 4096 + 64; 1 GiB: 8192 + 128; and 64 MiB with `-J size=8`
    // (2048 4 KiB blocks), whose area is still the default's 64.
    for (size, journal_mib) in [(4 * MIB, None), (64 * MIB, None), (1024 * MIB, None), (64 * MIB, Some(8u64))] {
        let name = format!("{} MiB -J {journal_mib:?}", size / MIB);
        let tmp = tempfile::tempdir().unwrap();
        let ours = tmp.path().join("ours.img");
        let theirs = tmp.path().join("mke2fs.img");

        std::fs::File::create(&theirs).unwrap().set_len(size).unwrap();
        let mut cmd = Command::new("mke2fs");
        cmd.args(["-F", "-q", "-t", "ext4", "-O", "fast_commit"]);
        if let Some(j) = journal_mib {
            cmd.arg("-J").arg(format!("size={j}"));
        }
        let out = cmd.arg(&theirs).output().unwrap();
        assert!(out.status.success(), "{name}: mke2fs: {}", String::from_utf8_lossy(&out.stderr));

        let dev = FileDevice::create(&ours, size).await.unwrap();
        let reference = Filesystem::open(FileDevice::open(&theirs).await.unwrap()).await.unwrap();
        let mut params = Params::new(Profile::Ext4).features("fast_commit").e2fsprogs(host_release());
        if let Some(j) = journal_mib {
            params.journal = JournalSize::Blocks((j * MIB / reference.block_size() as u64) as u32);
        }
        format(&dev, &params).await.unwrap();
        let fs = Filesystem::open(&dev).await.unwrap();
        let report = compare(&reference, &fs, &CompareOptions::structural()).await.unwrap();
        assert!(
            report.structurally_identical(),
            "{name}: structural differences from mke2fs:\n  {}",
            report
                .differences
                .iter()
                .map(|d| d.to_string())
                .collect::<Vec<_>>()
                .join("\n  ")
        );
        drop(fs);
        drop(reference);
        drop(dev);

        assert_eq!(journal_lines(&ours), journal_lines(&theirs), "{name}: journal differs from mke2fs");
        let out = Command::new("e2fsck").arg("-fn").arg(&ours).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "{name}: e2fsck -fn:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
