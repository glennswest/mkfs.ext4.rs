//! `-O bigalloc` against real `mke2fs`, `e2fsck` and `debugfs` (#12).
//!
//! The same size and cluster size are formatted by both. Their structure,
//! the `dumpe2fs` header and per-group lines (free clusters, table
//! positions, flags), and every reserved inode's `i_blocks` and block map as
//! `debugfs` prints them must agree; `e2fsck -fn` must find ours clean, and
//! this crate's checker must find both clean.
//!
//! Needs `mke2fs`, `dumpe2fs`, `debugfs` and `e2fsck` on the host; without
//! them the test says so and passes.

#![cfg(feature = "std")]

use std::path::Path;
use std::process::Command;

use mkfs_ext4::compare::{compare, CompareOptions};
use mkfs_ext4::device::FileDevice;
use mkfs_ext4::format::format;
use mkfs_ext4::fs::Filesystem;
use mkfs_ext4::fsck::{check, FsckOptions};
use mkfs_ext4::params::{E2fsprogs, Params, Profile};

const GIB: u64 = 1024 * 1024 * 1024;

fn have(tool: &str) -> bool {
    Command::new(tool).arg("-V").output().is_ok()
}

fn run(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{cmd:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// `dumpe2fs` lines that are geometry and accounting, not identity or time:
/// header fields and each group's placement and counts, checksums cut off.
fn layout(img: &Path) -> Vec<String> {
    const HEADER: &[&str] = &[
        "Filesystem features",
        "Inode count",
        "Block count",
        "Reserved block count",
        "Overhead clusters",
        "Free blocks",
        "Free inodes",
        "First block",
        "Block size",
        "Cluster size",
        "Reserved GDT blocks",
        "Blocks per group",
        "Clusters per group",
        "Inodes per group",
        "Inode blocks per group",
        "Flex block group size",
        "Total journal size",
        "Total journal blocks",
        "Journal backup",
    ];
    run(Command::new("dumpe2fs").arg(img))
        .lines()
        .map(str::trim)
        .filter(|l| {
            HEADER.iter().any(|k| l.starts_with(k))
                || l.starts_with("Group ")
                || l.contains("superblock at")
                || l.starts_with("Reserved GDT blocks at")
                || l.starts_with("Block bitmap at")
                || l.starts_with("Inode bitmap at")
                || l.starts_with("Inode table at")
                || l.contains("free clusters")
                || l.starts_with("Free blocks:")
        })
        .map(|l| {
            // Checksums cover the UUID; drop each `csum 0x…` pair.
            let mut words = Vec::new();
            let mut it = l.split_whitespace();
            while let Some(w) = it.next() {
                if w == "csum" {
                    it.next();
                } else {
                    words.push(w);
                }
            }
            words.join(" ").trim_end_matches(',').to_string()
        })
        .collect()
}

/// `debugfs stat` of the reserved inodes and lost+found / the orphan file:
/// the block count and the block map.
fn inodes(img: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for ino in [2, 7, 8, 11, 12] {
        let stat = run(Command::new("debugfs").arg("-R").arg(format!("stat <{ino}>")).arg(img));
        let mut map = false;
        for line in stat.lines() {
            if let Some(i) = line.find("Blockcount:") {
                out.push(format!("{ino}: {}", &line[i..]));
            }
            if line.starts_with("EXTENTS:") || line.starts_with("BLOCKS:") {
                map = true;
                continue;
            }
            if map && !line.trim().is_empty() {
                out.push(format!("{ino}: {}", line.trim()));
            }
        }
    }
    out
}


/// The release of the host's `mke2fs`, so ours formats as it does where
/// releases differ (#28).
fn host_release() -> E2fsprogs {
    let out = Command::new("mke2fs").arg("-V").output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    E2fsprogs::parse(&text).unwrap_or_default()
}

#[tokio::test]
async fn bigalloc_formats_as_mke2fs_does() {
    if !(have("mke2fs") && have("e2fsck") && have("debugfs"))
        || Command::new("dumpe2fs").arg("-V").output().is_err()
    {
        eprintln!("e2fsprogs not found: skipping the bigalloc differential test");
        return;
    }
    // 1 GiB with the default 16-block clusters (one group, the flex gap) and
    // with 16 KiB clusters (two groups); 5 GiB (three, the last short); 8 GiB
    // (four, packed); 3 and 64 GiB with 1 MiB clusters (one group and two).
    for (size, cluster) in [
        (GIB, None),
        (GIB, Some(16_384u32)),
        (5 * GIB, None),
        (8 * GIB, None),
        (3 * GIB, Some(1 << 20)),
        (64 * GIB, Some(1 << 20)),
    ] {
        let name = format!("{} GiB -C {cluster:?}", size / GIB);
        let tmp = tempfile::tempdir().unwrap();
        let ours = tmp.path().join("ours.img");
        let theirs = tmp.path().join("mke2fs.img");

        std::fs::File::create(&theirs).unwrap().set_len(size).unwrap();
        let mut cmd = Command::new("mke2fs");
        cmd.args(["-F", "-q", "-t", "ext4", "-O", "bigalloc"]);
        if let Some(c) = cluster {
            cmd.arg("-C").arg(c.to_string());
        }
        run(cmd.arg(&theirs));

        let dev = FileDevice::create(&ours, size).await.unwrap();
        let mut params = Params::new(Profile::Ext4).features("bigalloc").e2fsprogs(host_release());
        if let Some(c) = cluster {
            params = params.cluster_size(c);
        }
        format(&dev, &params).await.unwrap();

        let reference = Filesystem::open(FileDevice::open(&theirs).await.unwrap()).await.unwrap();
        let fs = Filesystem::open(&dev).await.unwrap();
        let report = compare(&reference, &fs, &CompareOptions::structural()).await.unwrap();
        assert!(
            report.structurally_identical(),
            "{name}: structural differences from mke2fs:\n  {}",
            report.differences.iter().map(|d| d.to_string()).collect::<Vec<_>>().join("\n  ")
        );
        drop(fs);
        drop(reference);

        // Both images check clean here, ours and the reference.
        let report = check(&dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(report.is_clean(), "{name}: ours: {:?}", report.problems);
        drop(dev);
        let mke2fs_dev = FileDevice::open(&theirs).await.unwrap();
        let report = check(&mke2fs_dev, &FsckOptions::check_only().force(true)).await.unwrap();
        assert!(report.is_clean(), "{name}: mke2fs's, by our checker: {:?}", report.problems);
        drop(mke2fs_dev);

        assert_eq!(layout(&ours), layout(&theirs), "{name}: dumpe2fs differs from mke2fs");
        assert_eq!(inodes(&ours), inodes(&theirs), "{name}: debugfs stat differs from mke2fs");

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
